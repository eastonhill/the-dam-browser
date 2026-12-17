// The Navigation API (HTML, "Navigation API": `window.navigation`, its
// history entries, the `navigate` event and `intercept()`).
//
// Runs before prelude.js and leaves one function, which prelude.js calls
// with what it needs and then deletes. Each window (the page's and each
// frame's) gets a Navigation through `makeNavigation(session)`, where the
// session is that window's side of session history: its entries (records
// `{ url, state }` shared with `history`), the current index, and the steps
// that change them. The Navigation API keeps its own fields on the records:
// `key`, `id` and `navState` (the serialized navigation API state, wrapped
// as `{ value }`, or null).
//
// The callers in prelude.js (pushState, location, links, forms, traversal,
// reload) fire the navigate event through `controller.fireNavigate(o,
// commit)`: it dispatches the event and, unless it was canceled or the
// navigation goes to another document, runs `commit(intercepted)` (the
// same-document change), then the intercept handlers, then settles the
// event with navigatesuccess or navigateerror.
Object.defineProperty(globalThis, '__navigationModule', {
  configurable: true,
  value: function navigationModule(deps) {
    'use strict';
    const { global, Event, EventTarget, ErrorEvent, DOMException, AbortController, signalAbort, evSet, defineHandlers, uuid } = deps;
    const promiseThen = Promise.prototype.then;
    const ILLEGAL = () => new TypeError('Illegal constructor');
    const token = Symbol('internal');
    // Internal slots of the objects scripts see.
    const slots = new WeakMap();
    const slot = o => slots.get(o);

    // Structured serialization for storage (the value is cloned now and
    // again on each getState()).
    const serialize = value => ({ value: structuredClone(value) });
    const deserialize = s => s ? structuredClone(s.value) : undefined;

    // Promises of the window's own realm, so results are its objects.
    function newPromise(realm) {
      const P = realm.Promise || Promise;
      let resolve, reject;
      const promise = new P((res, rej) => { resolve = res; reject = rej; });
      return { promise, resolve, reject, settled: false };
    }
    const markHandled = p => { promiseThen.call(p, undefined, () => {}); return p; };
    // Web IDL "wait for all": success once every promise fulfilled (each
    // through its own reaction, so a single promise takes one microtask).
    // The callbacks run within a promise job: listeners of the events they
    // fire must not run the later jobs early (HTML's "performing a
    // microtask checkpoint" flag).
    function inJob(f) {
      return v => {
        const held = deps.holdCheckpoints ? deps.holdCheckpoints(true) : false;
        try { f(v); } finally { if (deps.holdCheckpoints) deps.holdCheckpoints(held); }
      };
    }
    function waitForAll(promises, success, failure) {
      let left = promises.length, failed = false;
      success = inJob(success); failure = inJob(failure);
      if (left === 0) { success(); return; }
      for (const p of promises) {
        promiseThen.call(p, () => { if (!failed && --left === 0) success(); }, reason => { if (!failed) { failed = true; failure(reason); } });
      }
    }
    // A callback's result as a promise (a throw rejects it), Web IDL style.
    // If the callback's realm is no longer fully active (e.g. a detached iframe),
    // do not invoke it; return a promise rejected with a TypeError in `n.realm`.
    function invokeForPromise(n, f, thisArg, args) {
      const P = (n && n.realm && n.realm.Promise) || Promise;
      if (deps.isCallbackActive && !deps.isCallbackActive(f)) {
        const TE = (n && n.realm && n.realm.TypeError) || TypeError;
        return P.reject(new TE('Cannot invoke callback from a detached or inactive realm.'));
      }
      try { return P.resolve(f.apply(thisArg, args)); } catch (e) { return P.reject(e); }
    }

    // Cross-document state tracked per <iframe> element so NavigationActivation,
    // initial-about:blank detection, and cross-origin replace key isolation
    // survive document replacement in the same iframe.
    const frameNavState = new WeakMap();

    function originOfUrl(url, fallback) {
      if (!url) return fallback;
      if (/^about:(blank|srcdoc)([?#]|$)/i.test(url)) return fallback;
      try {
        const u = new URL(url);
        if (u.protocol === 'file:') return 'file://';
        return u.origin;
      } catch (e) {
        return fallback;
      }
    }
    function normOrigin(origin, url) {
      if (origin === 'null' && /^file:/i.test(url || '')) return 'file://';
      return origin;
    }
    function docHasNoReferrerMeta(realm) {
      try {
        const doc = realm && realm.document;
        if (!doc || typeof doc.querySelectorAll !== 'function') return false;
        const metas = doc.querySelectorAll('meta[name]');
        for (let i = 0; i < metas.length; i++) {
          const name = String(metas[i].getAttribute('name') || '').trim().toLowerCase();
          if (name === 'referrer') {
            const val = String(metas[i].getAttribute('content') || '').trim().toLowerCase();
            if (val === 'no-referrer' || val === 'never') return true;
          }
        }
      } catch (e) {}
      return false;
    }

    // ----- Interfaces -----------------------------------------------------------------------

    class NavigationHistoryEntry extends EventTarget {
      constructor(t) { if (t !== token) throw ILLEGAL(); super(); }
      get url() {
        const s = slot(this);
        if (!s.nav.active()) return '';
        if (s.record.doc !== s.nav.docId && s.record.noReferrer) return null;
        return /^javascript:/i.test(s.record.url || '') ? 'about:blank' : s.record.url;
      }
      get key() { const s = slot(this); return s.nav.active() ? s.record.key : ''; }
      get id() { const s = slot(this); return s.nav.active() ? s.record.id : ''; }
      get index() { const s = slot(this); return s.nav.active() ? s.nav.entries.indexOf(this) : -1; }
      get sameDocument() { const s = slot(this); return s.nav.active() && s.record.doc === s.nav.docId; }
      getState() { const s = slot(this); return s.nav.active() ? deserialize(s.record.navState) : undefined; }
    }
    defineHandlers(NavigationHistoryEntry.prototype, ['dispose']);

    class NavigationDestination {
      constructor(t) { if (t !== token) throw ILLEGAL(); }
      get url() { return slot(this).url; }
      get key() { const s = slot(this); return s.entry ? s.entry.key : s.key; }
      get id() { const s = slot(this); return s.entry ? s.entry.id : s.id; }
      get index() { const s = slot(this); return s.entry ? s.entry.index : -1; }
      get sameDocument() { return slot(this).sameDocument; }
      getState() { return deserialize(slot(this).state); }
    }

    class NavigationTransition {
      constructor(t) { if (t !== token) throw ILLEGAL(); }
      get navigationType() { return slot(this).navigationType; }
      get from() { return slot(this).from; }
      get to() { return slot(this).to; }
      get finished() { return slot(this).finished.promise; }
      get committed() { return slot(this).committed.promise; }
    }

    class NavigationActivation {
      constructor(t) { if (t !== token) throw ILLEGAL(); }
      get from() { return slot(this).from; }
      get entry() { return slot(this).entry; }
      get navigationType() { return slot(this).navigationType; }
    }

    class NavigationPrecommitController {
      constructor(t) { if (t !== token) throw ILLEGAL(); }
      redirect(url, options) {
        const { event, nav } = slot(this);
        const es = slot(event);
        if (!nav.active()) throw new nav.realm.DOMException('The document is not fully active.', 'InvalidStateError');
        if (es.interception !== 'intercepted' || !es.precommitRunning) throw new nav.realm.DOMException('redirect() can only be called before the navigation commits.', 'InvalidStateError');
        if (es.navigationType !== 'push' && es.navigationType !== 'replace') throw new nav.realm.DOMException('Only push and replace navigations can be redirected.', 'InvalidStateError');
        const href = nav.session.resolve(String(url));
        if (href === null) throw new nav.realm.DOMException(`Failed to execute 'redirect' on 'NavigationPrecommitController': Invalid URL '${url}'.`, 'SyntaxError');
        if (!nav.session.canRewriteUrl(href)) throw new nav.realm.DOMException(`Failed to execute 'redirect' on 'NavigationPrecommitController': A URL with origin '${new URL(href).origin}' cannot be used.`, 'SecurityError');
        options = options || {};
        if (options.state !== undefined) {
          let state;
          try { state = serialize(options.state); } catch (e) { throw new nav.realm.DOMException(e && e.message || 'The state could not be cloned.', 'DataCloneError'); }
          slot(es.destination).state = state;
          if (es.tracker) es.tracker.serializedState = state;
        }
        if (options.info !== undefined) { es.info = options.info; if (es.tracker) es.tracker.info = options.info; }
        if (options.history === 'push' || options.history === 'replace') es.navigationType = options.history;
        slot(es.destination).url = href;
      }
      addHandler(handler) {
        const { event, nav } = slot(this);
        const es = slot(event);
        if (!nav.active()) throw new nav.realm.DOMException("Failed to execute 'addHandler' on 'NavigationPrecommitController': The document is not fully active.", 'InvalidStateError');
        if (es.interception !== 'intercepted' || !es.precommitRunning) throw new nav.realm.DOMException("Failed to execute 'addHandler' on 'NavigationPrecommitController': addHandler() can only be called before the navigation commits.", 'InvalidStateError');
        if (typeof handler !== 'function') throw new nav.realm.TypeError("Failed to execute 'addHandler' on 'NavigationPrecommitController': parameter 1 is not of type 'Function'.");
        es.handlers.push(handler);
      }
    }

    // NavigateEvent: the dictionary's required members, then its state.
    class NavigateEvent extends Event {
      constructor(type, init) {
        if (arguments.length < 2 || init === null || typeof init !== 'object') throw new TypeError("Failed to construct 'NavigateEvent': 2 arguments required.");
        if (!(init.destination instanceof NavigationDestination)) throw new TypeError("Failed to construct 'NavigateEvent': required member destination is undefined.");
        if (!(init.signal instanceof deps.AbortSignal)) throw new TypeError("Failed to construct 'NavigateEvent': required member signal is undefined.");
        super(type, init);
        const navigationType = init.navigationType === undefined ? 'push' : String(init.navigationType);
        if (!['push', 'replace', 'reload', 'traverse'].includes(navigationType)) throw new TypeError(`Failed to construct 'NavigateEvent': The provided value '${navigationType}' is not a valid enum value of type NavigationType.`);
        slots.set(this, {
          navigationType, destination: init.destination, canIntercept: !!init.canIntercept, userInitiated: !!init.userInitiated,
          hashChange: !!init.hashChange, signal: init.signal, formData: init.formData == null ? null : init.formData,
          downloadRequest: init.downloadRequest == null ? null : String(init.downloadRequest), info: init.info,
          hasUAVisualTransition: !!init.hasUAVisualTransition, sourceElement: init.sourceElement == null ? null : init.sourceElement,
          interception: 'none', handlers: [], precommitHandlers: [], focusReset: null, scroll: null, nav: null, dispatching: false,
        });
      }
      get navigationType() { return slot(this).navigationType; }
      get destination() { return slot(this).destination; }
      get canIntercept() { return slot(this).canIntercept; }
      get userInitiated() { return slot(this).userInitiated; }
      get hashChange() { return slot(this).hashChange; }
      get signal() { return slot(this).signal; }
      get formData() { return slot(this).formData; }
      get downloadRequest() { return slot(this).downloadRequest; }
      get info() { return slot(this).info; }
      get hasUAVisualTransition() { return slot(this).hasUAVisualTransition; }
      get sourceElement() { return slot(this).sourceElement; }
      intercept(options) {
        const s = slot(this);
        const DE = s.nav ? s.nav.realm.DOMException : DOMException;
        checkInterceptable(this, s, 'intercept', DE);
        if (!s.canIntercept) throw new DE("Failed to execute 'intercept' on 'NavigateEvent': A navigation with URL '" + slot(s.destination).url + "' cannot be intercepted by in a window with origin '" + (s.nav ? s.nav.session.origin() : '') + "' and URL '" + (s.nav ? s.nav.session.url() : '') + "'.", 'SecurityError');
        if (!s.dispatching) throw new DE("Failed to execute 'intercept' on 'NavigateEvent': intercept() may only be called while the navigate event is being dispatched.", 'InvalidStateError');
        options = options == null ? {} : options;
        if (typeof options !== 'object' && typeof options !== 'function') throw new TypeError("Failed to execute 'intercept' on 'NavigateEvent': The provided value is not of type 'NavigationInterceptOptions'.");
        const handler = options.handler, precommitHandler = options.precommitHandler;
        if (handler === null || precommitHandler === null) throw new TypeError("Failed to execute 'intercept' on 'NavigateEvent': The provided callback is not a function.");
        if (handler != null && typeof handler !== 'function') throw new TypeError("Failed to execute 'intercept' on 'NavigateEvent': The 'handler' property is not a function.");
        if (precommitHandler != null && typeof precommitHandler !== 'function') throw new TypeError("Failed to execute 'intercept' on 'NavigateEvent': The 'precommitHandler' property is not a function.");
        const focusReset = options.focusReset, scroll = options.scroll;
        if (focusReset !== undefined && focusReset !== 'after-transition' && focusReset !== 'manual') throw new TypeError(`Failed to execute 'intercept' on 'NavigateEvent': The provided value '${focusReset}' is not a valid enum value of type NavigationFocusReset.`);
        if (scroll !== undefined && scroll !== 'after-transition' && scroll !== 'manual') throw new TypeError(`Failed to execute 'intercept' on 'NavigateEvent': The provided value '${scroll}' is not a valid enum value of type NavigationScrollBehavior.`);
        if (precommitHandler != null) {
          if (!this.cancelable) throw new DE("Failed to execute 'intercept' on 'NavigateEvent': Cannot use precommitHandler with a non-cancelable navigate event.", 'InvalidStateError');
          s.precommitHandlers.push(precommitHandler);
        }
        if (handler != null) s.handlers.push(handler);
        if (focusReset !== undefined) s.focusReset = focusReset;
        if (scroll !== undefined) s.scroll = scroll;
        s.interception = 'intercepted';
      }
      scroll() {
        const s = slot(this);
        const DE = s.nav ? s.nav.realm.DOMException : DOMException;
        checkInterceptable(this, s, 'scroll', DE);
        if (s.interception !== 'committed') throw new DE("Failed to execute 'scroll' on 'NavigateEvent': scroll() must be called after commit.", 'InvalidStateError');
        processScroll(this, s);
      }
    }
    function checkInterceptable(event, s, method, DE) {
      if (!event.isTrusted) throw new DE(`Failed to execute '${method}' on 'NavigateEvent': Events not fired by the browser cannot be intercepted.`, 'SecurityError');
      if (s.nav && !s.nav.active()) throw new DE(`Failed to execute '${method}' on 'NavigateEvent': The document is not fully active.`, 'InvalidStateError');
      if (method === 'intercept' && s.interception === 'none' && !s.dispatching) throw new DE(`Failed to execute '${method}' on 'NavigateEvent': intercept() may only be called while the navigate event is being dispatched.`, 'InvalidStateError');
      if (event.defaultPrevented) throw new DE(`Failed to execute '${method}' on 'NavigateEvent': The event has been canceled.`, 'InvalidStateError');
    }

    // HTML "process scroll behavior": a traversal restores the entry's
    // scroll position, anything else scrolls to the document's indicated
    // part or to the top.
    function processScroll(event, s) {
      s.interception = 'scrolled';
      const n = s.nav;
      if (!n || !n.session.scrollTo) return;
      if (s.navigationType === 'traverse') {
        const current = n.entries[n.index];
        // Not if the page scrolled meanwhile (HTML "restore scroll
        // position data": the document "has been scrolled").
        const now = n.session.scrollPosition ? n.session.scrollPosition() : null;
        const moved = now && s.scrollAtStart && (now[0] !== s.scrollAtStart[0] || now[1] !== s.scrollAtStart[1]);
        if (current && !moved) n.session.restoreScroll(slot(current).record);
      } else {
        n.session.scrollTo(n.session.url());
      }
    }
    // HTML "finish" a NavigateEvent: focus reset, then the scroll.
    function finishEvent(event, s, didFulfill) {
      if (s.interception === 'none' || s.interception === 'finished') return;
      const n = s.nav;
      if (!s.focusChanged && s.focusReset !== 'manual' && n.session.resetFocus) {
        try {
          const doc = n.realm && n.realm.document;
          const active = doc && doc.activeElement;
          if (active && active.disabled && typeof active.blur === 'function') active.blur();
        } catch (e) {}
        n.session.resetFocus();
      }
      if (didFulfill && s.scroll !== 'manual' && s.interception !== 'scrolled') processScroll(event, s);
      s.interception = 'finished';
    }

    class NavigationCurrentEntryChangeEvent extends Event {
      constructor(type, init) {
        if (arguments.length < 2 || init === null || typeof init !== 'object') throw new TypeError("Failed to construct 'NavigationCurrentEntryChangeEvent': 2 arguments required.");
        if (!(init.from instanceof NavigationHistoryEntry)) throw new TypeError("Failed to construct 'NavigationCurrentEntryChangeEvent': required member from is undefined.");
        super(type, init);
        const t = init.navigationType == null ? null : String(init.navigationType);
        if (t !== null && !['push', 'replace', 'reload', 'traverse'].includes(t)) throw new TypeError(`Failed to construct 'NavigationCurrentEntryChangeEvent': The provided value '${t}' is not a valid enum value of type NavigationType.`);
        slots.set(this, { navigationType: t, from: init.from });
      }
      get navigationType() { return slot(this).navigationType; }
      get from() { return slot(this).from; }
    }

    // ----- Navigation -----------------------------------------------------------------------

    class Navigation extends EventTarget {
      constructor(t) { if (t !== token) throw ILLEGAL(); super(); }
      entries() { const n = slot(this); n.checkInitialTransition(); return n.disabled() ? [] : n.entries.slice(); }
      get currentEntry() { const n = slot(this); n.checkInitialTransition(); return n.disabled() ? null : n.entries[n.index] || null; }
      updateCurrentEntry(options) {
        const n = slot(this);
        n.checkInitialTransition();
        if (options === null || typeof options !== 'object') throw new TypeError("Failed to execute 'updateCurrentEntry' on 'Navigation': 1 argument required, but only 0 present.");
        if (!('state' in options)) throw new TypeError("Failed to execute 'updateCurrentEntry' on 'Navigation': required member state is undefined.");
        const current = this.currentEntry;
        if (!current) throw new n.realm.DOMException("Failed to execute 'updateCurrentEntry' on 'Navigation': updateCurrentEntry() cannot be called when navigation.currentEntry is null.", 'InvalidStateError');
        let state;
        try { state = serialize(options.state); } catch (e) { throw rethrowClone(n, e); }
        slot(current).record.navState = state;
        n.fire(new NavigationCurrentEntryChangeEvent('currententrychange', { navigationType: null, from: current }));
      }
      get transition() { return slot(this).transition; }
      get activation() { const n = slot(this); n.checkInitialTransition(); return n.disabled() ? null : n.activation; }
      get canGoBack() { const n = slot(this); n.checkInitialTransition(); return !n.disabled() && n.index > 0; }
      get canGoForward() { const n = slot(this); n.checkInitialTransition(); return !n.disabled() && n.index >= 0 && n.index < n.entries.length - 1; }
      navigate(url, options) {
        const n = slot(this);
        n.checkInitialTransition();
        options = options || {};
        const href = n.session.resolve(String(url));
        if (href === null) return earlyError(n, new n.realm.DOMException(`Failed to execute 'navigate' on 'Navigation': Invalid URL '${url}'.`, 'SyntaxError'));
        const history = options.history === undefined ? 'auto' : String(options.history);
        if (!['auto', 'push', 'replace'].includes(history)) throw new TypeError(`Failed to execute 'navigate' on 'Navigation': The provided value '${history}' is not a valid enum value of type NavigationHistoryBehavior.`);
        if (/^javascript:/i.test(href)) {
          return earlyError(n, new n.realm.DOMException("Failed to execute 'navigate' on 'Navigation': Navigating to a javascript: URL is not supported.", 'NotSupportedError'));
        }
        if (history === 'push' && n.isInitialBlank()) {
          return earlyError(n, new n.realm.DOMException("Failed to execute 'navigate' on 'Navigation': A \"push\" navigation was explicitly requested, but only a \"replace\" navigation is possible when navigating from the initial about:blank document.", 'NotSupportedError'));
        }
        let state = null;
        if (options.state !== undefined) {
          try { state = serialize(options.state); } catch (e) { return earlyError(n, rethrowClone(n, e)); }
        }
        if (!n.session.fullyActive()) return earlyError(n, notActive(n, 'navigate'));
        if (n.session.unloading() || n.inBeforeUnload) return earlyError(n, new n.realm.DOMException("Failed to execute 'navigate' on 'Navigation': Navigation is not allowed while the document is unloading.", 'InvalidStateError'));
        const tracker = n.upcomingNonTraverse = newTracker(n, options.info, state, null);
        let kind = history;
        if (kind === 'auto') kind = href === n.session.url() || n.isInitialBlank() ? 'replace' : 'push';
        try {
          n.session.navigate(href, kind, { navState: state, info: options.info, api: true });
        } finally {
          n.inBeforeUnload = false;
        }
        if (n.upcomingNonTraverse === tracker) {
          n.upcomingNonTraverse = null;
          return earlyError(n, new n.realm.DOMException('The navigation was aborted.', 'AbortError'));
        }
        return trackerResult(n, tracker);
      }
      reload(options) {
        const n = slot(this);
        options = options || {};
        let state = null;
        if (options.state !== undefined) {
          try { state = serialize(options.state); } catch (e) { return earlyError(n, rethrowClone(n, e)); }
        } else if (this.currentEntry) {
          state = slot(this.currentEntry).record.navState || null;
        }
        if (!n.session.fullyActive()) return earlyError(n, notActive(n, 'reload'));
        if (n.session.unloading() || n.inBeforeUnload) return earlyError(n, new n.realm.DOMException("Failed to execute 'reload' on 'Navigation': Navigation is not allowed while the document is unloading.", 'InvalidStateError'));
        const tracker = n.upcomingNonTraverse = newTracker(n, options.info, state, null);
        try {
          n.session.reload({ navState: state, info: options.info, api: true });
        } finally {
          n.inBeforeUnload = false;
        }
        if (n.upcomingNonTraverse === tracker) {
          n.upcomingNonTraverse = null;
          return earlyError(n, new n.realm.DOMException('The navigation was aborted.', 'AbortError'));
        }
        return trackerResult(n, tracker);
      }
      traverseTo(key, options) {
        const n = slot(this);
        key = String(key);
        if (!this.currentEntry) return earlyError(n, new n.realm.DOMException("Failed to execute 'traverseTo' on 'Navigation': Invalid state.", 'InvalidStateError'));
        if (!n.entries.some(e => slot(e).record.key === key)) return earlyError(n, new n.realm.DOMException("Failed to execute 'traverseTo' on 'Navigation': Invalid key.", 'InvalidStateError'));
        return traversal(n, key, options, 'traverseTo');
      }
      back(options) {
        const n = slot(this);
        if (!this.currentEntry || n.index === 0) return earlyError(n, new n.realm.DOMException("Failed to execute 'back' on 'Navigation': Cannot go back.", 'InvalidStateError'));
        return traversal(n, slot(n.entries[n.index - 1]).record.key, options, 'back');
      }
      forward(options) {
        const n = slot(this);
        if (!this.currentEntry || n.index >= n.entries.length - 1) return earlyError(n, new n.realm.DOMException("Failed to execute 'forward' on 'Navigation': Cannot go forward.", 'InvalidStateError'));
        return traversal(n, slot(n.entries[n.index + 1]).record.key, options, 'forward');
      }
    }
    defineHandlers(Navigation.prototype, ['navigate', 'navigatesuccess', 'navigateerror', 'currententrychange']);

    for (const [C, name] of [[Navigation, 'Navigation'], [NavigationHistoryEntry, 'NavigationHistoryEntry'], [NavigationDestination, 'NavigationDestination'],
      [NavigationTransition, 'NavigationTransition'], [NavigationActivation, 'NavigationActivation'], [NavigationPrecommitController, 'NavigationPrecommitController'],
      [NavigateEvent, 'NavigateEvent'], [NavigationCurrentEntryChangeEvent, 'NavigationCurrentEntryChangeEvent']]) {
      Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
    }

    function notActive(n, method) {
      return new n.realm.DOMException(`Failed to execute '${method}' on 'Navigation': The document is not fully active.`, 'InvalidStateError');
    }
    function rethrowClone(n, e) {
      if (e && e.name === 'DataCloneError' && !(e instanceof n.realm.DOMException)) return new n.realm.DOMException(e.message, 'DataCloneError');
      return e;
    }

    // An API method tracker: the promises navigate(), reload() and the
    // traversals return.
    function newTracker(n, info, serializedState, key) {
      const committed = newPromise(n.realm), finished = newPromise(n.realm);
      markHandled(committed.promise); markHandled(finished.promise);
      return { info, serializedState, key, committed, finished, committedTo: null };
    }
    function trackerResult(n, tracker) {
      const result = new n.realm.Object();
      result.committed = tracker.committed.promise;
      result.finished = tracker.finished.promise;
      return result;
    }
    function earlyError(n, error) {
      const result = new n.realm.Object();
      const P = n.realm.Promise || Promise;
      result.committed = markHandled(P.reject(error));
      result.finished = markHandled(P.reject(error));
      return result;
    }
    function settle(d, ok, value) {
      if (d.settled) return;
      d.settled = true;
      (ok ? d.resolve : d.reject)(value);
    }
    function trackerCommitted(n, tracker, entry) {
      if (tracker.committedTo) return;
      tracker.committedTo = entry;
      if (tracker.serializedState) slot(entry).record.navState = tracker.serializedState;
    }
    function rejectTracker(n, tracker, error) {
      if (tracker.committedTo) settle(tracker.committed, true, tracker.committedTo);
      else settle(tracker.committed, false, error);
      settle(tracker.finished, false, error);
      forgetTracker(n, tracker);
    }
    function resolveTrackerFinished(n, tracker) {
      settle(tracker.finished, true, tracker.committedTo);
      forgetTracker(n, tracker);
    }
    function forgetTracker(n, tracker) {
      if (n.ongoingTracker === tracker) n.ongoingTracker = null;
      if (n.upcomingNonTraverse === tracker) n.upcomingNonTraverse = null;
      if (tracker.key !== null && n.upcomingTraverse.get(tracker.key) === tracker) n.upcomingTraverse.delete(tracker.key);
    }

    // "Perform a navigation API traversal".
    function traversal(n, key, options, method) {
      if (!n.session.fullyActive()) return earlyError(n, notActive(n, method));
      if (n.session.unloading() || n.inBeforeUnload) return earlyError(n, new n.realm.DOMException(`Failed to execute '${method}' on 'Navigation': Navigation is not allowed while the document is unloading.`, 'InvalidStateError'));
      const current = n.entries[n.index];
      if (slot(current).record.key === key) {
        const result = new n.realm.Object();
        const P = n.realm.Promise || Promise;
        result.committed = P.resolve(current);
        result.finished = P.resolve(current);
        return result;
      }
      const existing = n.upcomingTraverse.get(key);
      if (existing) return trackerResult(n, existing);
      const tracker = newTracker(n, options ? options.info : undefined, null, key);
      n.upcomingTraverse.set(key, tracker);
      n.session.traverseLater(() => {
        if (n.upcomingTraverse.get(key) !== tracker) return;
        const index = n.session.records().findIndex(r => r.key === key);
        if (!n.session.fullyActive()) { rejectTracker(n, tracker, new n.realm.DOMException('The navigation was aborted.', 'AbortError')); return; }
        if (index < 0) { rejectTracker(n, tracker, new n.realm.DOMException('The entry to traverse to was removed.', 'InvalidStateError')); return; }
        if (index === n.session.index()) { trackerCommitted(n, tracker, n.entries[n.index]); settle(tracker.committed, true, n.entries[n.index]); resolveTrackerFinished(n, tracker); return; }
        try {
          n.session.traverse(index, { info: tracker.info });
        } finally {
          n.inBeforeUnload = false;
        }
        // Still upcoming: the traversal did not reach the navigate event.
        if (n.upcomingTraverse.get(key) === tracker) rejectTracker(n, tracker, new n.realm.DOMException('The navigation was aborted.', 'AbortError'));
      });
      return trackerResult(n, tracker);
    }

    // The NavigationHistoryEntry of a record (one per record).
    function entryFor(n, record) {
      let e = n.byRecord.get(record);
      if (!e) {
        e = new NavigationHistoryEntry(token);
        slots.set(e, { nav: n, record });
        n.byRecord.set(record, e);
      }
      return e;
    }
    function stamp(record, key) {
      if (!record.key) record.key = key || uuid();
      if (!record.id) record.id = uuid();
      if (record.navState === undefined) record.navState = null;
      if (record.doc === undefined) record.doc = null;
    }
    // Rebuild the entry list from the session's records, exposing only the
    // contiguous same-origin block containing the current session entry.
    function sync(n, kind) {
      const old = n.entries[n.index] || null;
      const records = n.session.records();
      const index = n.session.index();
      const curOrigin = normOrigin(n.session.origin(), n.session.url());
      const curRec = records[index];
      // When traversing back to an entry that shares a document group with
      // other entries, restore sameDocument across the whole document group.
      if (curRec && curRec.docGroup && curRec.doc && curRec.docGroup !== curRec.doc) {
        const oldGroup = curRec.docGroup, newDoc = curRec.doc;
        for (let i = 0; i < records.length; i++) {
          if (records[i].docGroup === oldGroup) {
            records[i].doc = newDoc;
            records[i].docGroup = newDoc;
          }
        }
      }
      const noRef = docHasNoReferrerMeta(n.realm);
      for (let i = 0; i < records.length; i++) {
        const r = records[i];
        if (r.doc == null) r.doc = n.docId;
        if (r.doc === n.docId) {
          r.docGroup = n.docId;
          r.origin = curOrigin;
          if (noRef) r.noReferrer = true;
        } else if (!r.origin) {
          r.origin = originOfUrl(r.url, curOrigin);
        }
        stamp(r, kind === 'replace' && i === index && old ? slot(old).record.key : null);
      }
      // HTML: only contiguous entries same-origin with the current entry are exposed.
      let lo = index, hi = index;
      if (index >= 0 && index < records.length) {
        while (lo > 0 && records[lo - 1].origin === curOrigin) lo--;
        while (hi + 1 < records.length && records[hi + 1].origin === curOrigin) hi++;
      }
      const slice = index >= 0 && index < records.length ? records.slice(lo, hi + 1) : [];
      const entries = slice.map(r => entryFor(n, r));
      const disposed = n.entries.filter(e => !entries.includes(e));
      n.entries = entries;
      n.index = index >= 0 && index < records.length ? index - lo : -1;
      return { old, disposed };
    }

    function makeNavigation(session) {
      const realm = session.realm || global;
      const frameEl = realm && realm !== global ? realm.frameElement || null : null;
      const prevFrame = frameEl ? frameNavState.get(frameEl) : null;
      const initRecords = session.records();
      const initIndex = session.index();
      const curOrigin = normOrigin(session.origin(), session.url());
      // A navigated-to `about:blank` is NOT the initial `about:blank` document,
      // while a document that started as the initial `about:blank` remains so
      // across same-document fragment changes until its URL leaves `about:blank`.
      let n;
      const isInitialBlankNow = () => {
        if (!session.initialAboutBlank()) return false;
        if (n && n.wasInitialBlank) return true;
        return session.records().length <= 1 && !(prevFrame && (prevFrame.pending || !prevFrame.wasInitialAboutBlank));
      };
      const isInitialBlank = isInitialBlankNow();
      // Cross-origin replace must not inherit the previous origin's key.
      if (prevFrame && prevFrame.pending && prevFrame.pending.navType === 'replace' && prevFrame.pending.fromOrigin !== curOrigin && initRecords[initIndex]) {
        initRecords[initIndex].key = uuid();
      }
      const navigation = new Navigation(token);
      n = {
        session, realm, navigation, frameEl,
        docId: session.docId || uuid(),
        lastDoc: realm && realm.document || null,
        wasInitialBlank: isInitialBlank,
        isInitialBlank: isInitialBlankNow,
        checkInitialTransition() {
          if (n.wasInitialBlank && !n.isInitialBlank()) {
            n.wasInitialBlank = false;
            sync(n, 'replace');
            const cur = n.entries[n.index];
            if (cur) {
              const act = new NavigationActivation(token);
              slots.set(act, { from: null, entry: cur, navigationType: 'replace' });
              n.activation = act;
            }
          }
        },
        inBeforeUnload: false,
        entries: [], index: -1, byRecord: new WeakMap(),
        transition: null, activation: null,
        ongoingEvent: null, ongoingTracker: null,
        upcomingNonTraverse: null, upcomingTraverse: new Map(),
        active: () => session.fullyActive(),
        // An opaque origin disables it; file: URLs (whose origin the URL
        // Standard leaves opaque) are treated as a tuple origin here.
        disabled: () => !session.fullyActive() || n.isInitialBlank() || (session.origin() === 'null' && !/^file:/i.test(session.url())),
        fire(event) { evSet(event, 'isTrusted', true); return navigation.dispatchEvent(event); },
      };
      slots.set(navigation, n);
      sync(n, 'push');
      const current = n.entries[n.index];
      if (current) {
        let actType = session.activationType ? session.activationType() : 'push';
        let actFrom = null;
        if (prevFrame) {
          const pend = prevFrame.pending;
          if (pend) {
            actType = pend.fromInitialAboutBlank ? 'replace' : pend.navType;
            if (pend.fromInitialAboutBlank) {
              actFrom = null;
            } else if (actType === 'reload') {
              actFrom = current;
            } else if (pend.fromOrigin === curOrigin && pend.fromRecord) {
              if (actType === 'replace') {
                actFrom = entryFor(n, pend.fromRecord);
              } else if (actType === 'traverse') {
                const candidate = entryFor(n, pend.fromRecord);
                actFrom = n.entries.includes(candidate) ? candidate : null;
              } else {
                actFrom = entryFor(n, pend.fromRecord);
              }
            }
          } else if (prevFrame.wasInitialAboutBlank && !isInitialBlank) {
            actType = 'replace';
            actFrom = null;
          } else if (prevFrame.lastRecord) {
            const curRec = slot(current).record;
            if (curRec === prevFrame.lastRecord) {
              actType = 'reload';
              actFrom = current;
            } else if (initRecords.includes(prevFrame.lastRecord)) {
              const prevIdx = initRecords.indexOf(prevFrame.lastRecord);
              actType = prevIdx === initIndex - 1 ? 'push' : 'traverse';
              if (prevFrame.lastOrigin === curOrigin) {
                const candidate = entryFor(n, prevFrame.lastRecord);
                actFrom = n.entries.includes(candidate) ? candidate : null;
              }
            }
          }
        }
        const activation = new NavigationActivation(token);
        slots.set(activation, { from: actFrom, entry: current, navigationType: actType });
        n.activation = activation;
      }
      if (frameEl) {
        frameNavState.set(frameEl, {
          lastRecord: initRecords[initIndex] || null,
          lastOrigin: curOrigin,
          wasInitialAboutBlank: isInitialBlank,
          pending: null,
        });
        // If this iframe is removed while a committed navigation is in progress
        // (between navigate and navigatesuccess), abort the ongoing navigation
        // before disconnecting so navigateerror and finished reject properly.
        if (!frameEl._navRemoveHooked) {
          frameEl._navRemoveHooked = true;
          const origRemove = frameEl.remove;
          if (typeof origRemove === 'function') {
            Object.defineProperty(frameEl, 'remove', {
              configurable: true, writable: true,
              value: function remove() {
                const fs = frameNavState.get(this);
                const activeNav = fs && fs.nav;
                if (activeNav && activeNav.ongoingEvent && !slot(activeNav.ongoingEvent).dispatching) {
                  abortOngoing(activeNav);
                }
                return origRemove.apply(this, arguments);
              },
            });
          }
        }
        frameNavState.get(frameEl).nav = n;
      }
      // Wrap realm.dispatchEvent so beforeunload synchronously marks unloading
      // (before onbeforeunload runs) and javascript: URL document replacements
      // refresh the current entry's id on load.
      if (realm && typeof realm.dispatchEvent === 'function') {
        let owner = realm;
        while (owner && !Object.prototype.hasOwnProperty.call(owner, 'dispatchEvent')) {
          owner = Object.getPrototypeOf(owner);
        }
        const target = owner || realm;
        const desc = Object.getOwnPropertyDescriptor(target, 'dispatchEvent');
        const origDispatch = desc ? desc.value : realm.dispatchEvent;
        if (typeof origDispatch === 'function') {
          try {
            Object.defineProperty(target, 'dispatchEvent', {
              configurable: desc ? desc.configurable : true,
              writable: desc ? desc.writable : true,
              enumerable: desc ? desc.enumerable : true,
              value: function dispatchEvent(ev) {
                if (this == null || this === realm) {
                  if (ev && ev.type === 'beforeunload') {
                    n.inBeforeUnload = true;
                    try { return origDispatch.apply(this, arguments); } finally { n.inBeforeUnload = false; }
                  }
                  if (ev && ev.type === 'load' && realm.document && realm.document !== n.lastDoc) {
                    n.lastDoc = realm.document;
                    const cur = n.entries[n.index];
                    if (cur) slot(cur).record.id = uuid();
                  }
                }
                return origDispatch.apply(this, arguments);
              },
            });
          } catch (e) {}
        }
      }
      // Hook window.stop() so stopping aborts the ongoing navigation.
      if (realm && (typeof realm === 'object' || typeof realm === 'function')) {
        const origStop = typeof realm.stop === 'function' ? realm.stop : null;
        try {
          Object.defineProperty(realm, 'stop', {
            configurable: true, writable: true, enumerable: true,
            value: function stop() {
              if (n.ongoingEvent) abortOngoing(n);
              if (origStop) return origStop.apply(this, arguments);
            },
          });
        } catch (e) {}
      }

      const controller = {
        navigation,
        // The records changed for a same-document navigation ("update the
        // navigation API entries for a same-document navigation").
        committed(kind) { committed(n, kind); },
        // Fire the navigate event; see the top of this file.
        fireNavigate(o, commit) { return fireNavigate(n, o, commit); },
        // The entry `record` is (for a traversal's destination).
        entryOf(record) { return entryFor(n, record); },
        // Abort the ongoing navigation (window.stop(), a new navigation).
        abort() { if (n.ongoingEvent) abortOngoing(n); },
        // The navigation going to another document was given up.
        hasOngoing() { return !!n.ongoingEvent; },
        // Focus moved ("focus changed during ongoing navigation").
        focusChanged() { if (n.ongoingEvent) slot(n.ongoingEvent).focusChanged = true; },
      };
      return controller;
    }

    function committed(n, kind) {
      if (n.disabled()) { sync(n, kind); return; }
      const { old, disposed } = sync(n, kind);
      const current = n.entries[n.index];
      // HTML: a non-API fragment navigation copies the previous entry's
      // navigation API state onto the new entry.
      if (old && current && current !== old && n.ongoingEvent) {
        const es = slot(n.ongoingEvent);
        if (es.hashChange && !es.tracker && slot(current).record.navState === null && slot(old).record.navState !== null) {
          slot(current).record.navState = slot(old).record.navState;
        }
      }
      if (n.frameEl && current) {
        const fs = frameNavState.get(n.frameEl);
        if (fs) {
          fs.lastRecord = slot(current).record;
          fs.lastOrigin = normOrigin(n.session.origin(), n.session.url());
        }
      }
      const tracker = n.ongoingTracker;
      if (tracker && !tracker.committedTo) trackerCommitted(n, tracker, current);
      if (old) n.fire(new NavigationCurrentEntryChangeEvent('currententrychange', { navigationType: kind, from: old }));
      if (tracker && tracker.committedTo === current) settle(tracker.committed, true, current);
      if (n.transition) settle(slot(n.transition).committed, true, undefined);
      for (const e of disposed) {
        const ev = new Event('dispose');
        evSet(ev, 'isTrusted', true);
        e.dispatchEvent(ev);
      }
    }

    // "Abort the ongoing navigation".
    function abortOngoing(n, error) {
      const event = n.ongoingEvent;
      const es = slot(event);
      if (error === undefined) error = new n.realm.DOMException('The navigation was aborted.', 'AbortError');
      if (es.dispatching && event.cancelable) event.preventDefault();
      n.ongoingEvent = null;
      signalAbort(es.signal, error);
      fireError(n, error);
      if (n.ongoingTracker) rejectTracker(n, n.ongoingTracker, error);
      if (n.transition) {
        const ts = slot(n.transition);
        if (es.interception === 'committed' || es.interception === 'scrolled') settle(ts.committed, true, undefined);
        else settle(ts.committed, false, error);
        settle(ts.finished, false, error);
        n.transition = null;
      }
    }
    // navigateerror, with the error's message and where it was thrown
    // (HTML "extract error information", as `error` events have them).
    function fireError(n, error) {
      const init = { error, message: '', filename: '', lineno: 0, colno: 0 };
      try {
        const parseFrame = stackStr => {
          const lines = String(stackStr || '').split('\n');
          let fallback = null;
          for (const line of lines) {
            const m = /(?:\(|at )([^()\s]+):(\d+):(\d+)\)?/.exec(line);
            if (!m) continue;
            if (!fallback) fallback = m;
            if (/^(?:https?|file):/i.test(m[1])) return m;
          }
          return fallback;
        };
        const at = parseFrame(error && typeof error === 'object' ? error.stack : '') || parseFrame(new Error().stack) || [];
        init.message = 'Uncaught ' + (error && typeof error === 'object' && error.name ? error.name + ': ' + (error.message || '') : String(error));
        init.filename = at[1] || n.session.url();
        init.lineno = Number(at[2]) || 0;
        init.colno = Number(at[3]) || 0;
      } catch (e) {}
      n.fire(new ErrorEvent('navigateerror', init));
    }

    // Whether a document at `docUrl` could have its URL changed to `target`
    // (HTML, "can have its URL rewritten").
    function canRewrite(docUrl, target) {
      let a, b;
      try { a = new URL(docUrl); b = new URL(target); } catch (e) { return false; }
      if (a.protocol !== b.protocol || a.username !== b.username || a.password !== b.password || a.host !== b.host) return false;
      if (a.protocol === 'http:' || a.protocol === 'https:') return true;
      if (a.protocol === 'file:' && a.pathname !== b.pathname) return false;
      return a.pathname === b.pathname && a.search === b.search;
    }
    const withoutFragment = u => u.split('#')[0];

    // The inner navigate event firing algorithm. `o`: navigationType, url,
    // sameDocument, record (a traversal's destination), state (navigation
    // API state, serialized), classicState, info, userInitiated,
    // sourceElement, formData, downloadRequest, historyApi, cancelable.
    // `commit(intercepted)` makes the same-document change and may return a
    // function to run after the handlers started (popstate for traversals).
    // Returns 'continue' (go on to another document), 'canceled', or 'done'.
    function recordPendingFrameNav(n, navType) {
      if (!n.frameEl) return;
      const curRec = n.entries[n.index] ? slot(n.entries[n.index]).record : (n.session.records()[n.session.index()] || null);
      const curOrigin = normOrigin(n.session.origin(), n.session.url());
      const wasInit = n.isInitialBlank();
      frameNavState.set(n.frameEl, {
        nav: n,
        lastRecord: curRec,
        lastOrigin: curOrigin,
        wasInitialAboutBlank: wasInit,
        pending: {
          navType,
          fromRecord: curRec,
          fromOrigin: curOrigin,
          fromInitialAboutBlank: wasInit,
        },
      });
    }

    function fireNavigate(n, o, commit) {
      // javascript: URLs do not fire a navigate event, but still abort any
      // ongoing navigation.
      if (/^javascript:/i.test(o.url || '')) {
        for (let i = 0; n.ongoingEvent && i < 100; i++) abortOngoing(n);
        if (o.navigationType !== 'traverse') n.upcomingNonTraverse = null;
        return 'continue';
      }
      if (n.disabled()) {
        // Consume any upcoming tracker so initial about:blank navigations do
        // not falsely abort with AbortError.
        if (o.navigationType === 'traverse') {
          if (o.record && o.record.key) n.upcomingTraverse.delete(o.record.key);
        } else {
          n.upcomingNonTraverse = null;
        }
        if (!o.sameDocument) {
          recordPendingFrameNav(n, o.navigationType);
          return 'continue';
        }
        const after = commit(false);
        if (typeof after === 'function') after();
        return 'done';
      }
      // A navigation started from navigateerror is aborted in turn.
      for (let i = 0; n.ongoingEvent && i < 100; i++) abortOngoing(n);
      let tracker;
      if (o.navigationType === 'traverse') {
        tracker = n.upcomingTraverse.get(o.record.key) || null;
        if (tracker) n.upcomingTraverse.delete(o.record.key);
      } else {
        tracker = n.upcomingNonTraverse;
        n.upcomingNonTraverse = null;
      }
      n.ongoingTracker = tracker;
      if (tracker && o.info === undefined) o.info = tracker.info;
      const destination = new NavigationDestination(token);
      const destEntry = o.navigationType === 'traverse' ? entryFor(n, o.record) : null;
      slots.set(destination, {
        url: o.url, entry: destEntry, sameDocument: !!o.sameDocument,
        key: destEntry ? o.record.key : '', id: destEntry ? o.record.id : '',
        state: destEntry ? o.record.navState : o.navigationType === 'reload' && o.state === undefined ? (n.entries[n.index] && slot(n.entries[n.index]).record.navState) : (o.state || null),
      });
      const docUrl = n.session.url();
      const traverse = o.navigationType === 'traverse';
      const canIntercept = canRewrite(docUrl, o.url) && (!traverse || !!o.sameDocument);
      const cancelable = o.cancelable !== undefined ? !!o.cancelable : (!traverse || !!o.sameDocument);
      const hashChange = !o.historyApi && !traverse ? !!o.sameDocument && withoutFragment(o.url) === withoutFragment(docUrl) && o.url !== docUrl
        : traverse ? !!o.sameDocument && withoutFragment(o.url) === withoutFragment(docUrl) && o.url !== docUrl : false;
      const ac = new AbortController();
      const event = new NavigateEvent('navigate', {
        cancelable, navigationType: o.navigationType, destination, canIntercept, userInitiated: !!o.userInitiated, hashChange,
        signal: ac.signal, formData: o.formData || null, downloadRequest: o.downloadRequest == null ? null : o.downloadRequest,
        info: o.info, sourceElement: o.sourceElement || null,
      });
      const es = slot(event);
      es.nav = n;
      es.tracker = tracker;
      es.controller = ac;
      evSet(event, 'isTrusted', true);
      n.ongoingEvent = event;
      es.focusChanged = false;
      es.scrollAtStart = n.session.scrollPosition ? n.session.scrollPosition() : null;
      es.dispatching = true;
      let notCanceled;
      try { notCanceled = n.navigation.dispatchEvent(event); } finally { es.dispatching = false; }
      if (!n.session.fullyActive()) {
        if (n.ongoingEvent === event) abortOngoing(n);
        return 'canceled';
      }
      if (!notCanceled) {
        if (n.ongoingEvent === event && !ac.signal.aborted) abortOngoing(n);
        return 'canceled';
      }
      if (n.ongoingEvent !== event) {
        // Something during dispatch (a new navigation) aborted this one.
        return 'canceled';
      }
      const intercepted = es.interception !== 'none';
      if (!intercepted && !o.sameDocument) {
        // Navigating a non-file document to a file: URL is blocked -> abort.
        if (/^file:/i.test(o.url || '') && !/^file:/i.test(docUrl || '')) {
          abortOngoing(n);
          return 'canceled';
        }
        recordPendingFrameNav(n, o.navigationType);
        // To another document: the tracker's promises never settle here.
        return 'continue';
      }
      if (intercepted) {
        const transition = new NavigationTransition(token);
        const committedD = newPromise(n.realm), finishedD = newPromise(n.realm);
        markHandled(committedD.promise); markHandled(finishedD.promise);
        slots.set(transition, { navigationType: o.navigationType, from: n.entries[n.index], to: destination, committed: committedD, finished: finishedD });
        n.transition = transition;
      }
      const fail = reason => {
        if (!n.session.fullyActive() || ac.signal.aborted) return;
        if (n.ongoingEvent === event) n.ongoingEvent = null;
        finishEvent(event, es, false);
        signalAbort(ac.signal, reason);
        fireError(n, reason);
        if (tracker) rejectTracker(n, tracker, reason);
        if (n.transition && intercepted) {
          const ts = slot(n.transition);
          settle(ts.committed, false, reason);
          settle(ts.finished, false, reason);
          n.transition = null;
        }
      };
      const succeed = () => {
        if (!n.session.fullyActive() || ac.signal.aborted) return;
        if (n.ongoingEvent === event) n.ongoingEvent = null;
        finishEvent(event, es, true);
        const ev = new Event('navigatesuccess');
        n.fire(ev);
        if (tracker) resolveTrackerFinished(n, tracker);
        if (n.transition && intercepted) {
          settle(slot(n.transition).finished, true, undefined);
          n.transition = null;
        }
      };
      const runCommit = () => {
        if (intercepted) es.interception = 'committed';
        let after;
        if (intercepted) o.url = slot(destination).url;
        if (intercepted && o.navigationType === 'reload') committed(n, 'reload');
        else after = commit(intercepted, { url: slot(destination).url, navigationType: es.navigationType, state: slot(destination).state });
        const promises = [];
        for (const h of es.handlers) promises.push(invokeForPromise(n, h, event, []));
        // A traversal's popstate comes once the handlers are under way.
        if (typeof after === 'function') after();
        waitForAll(promises.length ? promises : [Promise.resolve()], succeed, fail);
      };
      if (es.precommitHandlers.length) {
        const pc = new NavigationPrecommitController(token);
        slots.set(pc, { event, nav: n });
        es.precommitRunning = true;
        const promises = es.precommitHandlers.map(h => invokeForPromise(n, h, event, [pc]));
        waitForAll(promises, () => {
          es.precommitRunning = false;
          if (!n.session.fullyActive() || ac.signal.aborted || n.ongoingEvent !== event) return;
          runCommit();
        }, reason => { es.precommitRunning = false; fail(reason); });
      } else {
        runCommit();
      }
      return 'done';
    }

    function makePageSwapActivation(navObj, finalUrl, navType, targetRecord) {
      const n = slot(navObj);
      if (!n) return null;
      n.checkInitialTransition();
      if (n.disabled()) return null;
      const from = n.entries[n.index] || null;
      if (!from) return null;
      const type = ['push', 'replace', 'reload', 'traverse'].includes(navType) ? navType : 'push';
      let entry;
      if (type === 'reload') {
        entry = from;
      } else if (type === 'traverse' && targetRecord) {
        entry = entryFor(n, targetRecord);
      } else {
        entry = new NavigationHistoryEntry(token);
        slots.set(entry, { nav: n, record: { url: String(finalUrl || ''), key: '', id: '', doc: Symbol('next-doc'), navState: null } });
      }
      const act = new NavigationActivation(token);
      slots.set(act, { from, entry, navigationType: type });
      return act;
    }

    const classes = {
      Navigation, NavigationHistoryEntry, NavigationDestination, NavigationTransition, NavigationActivation,
      NavigationPrecommitController, NavigateEvent, NavigationCurrentEntryChangeEvent,
    };
    return { makeNavigation, classes, canRewrite, makePageSwapActivation };
  },
});
