// Text tracks: the `<track>` element, the text track model and its API
// (HTML 4.8.11.11: TextTrack, TextTrackList, TextTrackCueList,
// TextTrackCue, "time marches on" of 4.8.11.8), and WebVTT's cues,
// regions and their display (W3C WebVTT: VTTCue, VTTRegion, section 7 "the
// rules for updating the display of WebVTT text tracks").
//
// The parsers are native (webvtt.rs, through `__vtt`): a file becomes cues,
// regions and style sheets; a cue's text becomes a node tree. The cues
// that show are drawn from the video's shadow tree, which layout draws
// over the picture (slop_layout: a video's overlay): one box per cue, its
// numbers from the cue's settings, its look from the user agent style
// sheet (`[x-slop-cue]`), from `::cue` rules (matched as parts of the
// shadow tree, slop_css) and from the file's STYLE blocks.
//
// Like navigation.js this runs before prelude.js, which calls the function
// with what it needs.
Object.defineProperty(globalThis, '__textTrackModule', {
  configurable: true,
  value: function textTrackModule(deps) {
    'use strict';
    const { global, dom, wrap, evSet, defineOn, defineHandlers, networkRequest, mediaField, mediaPause, markShadow, blobText, vtt } = deps;
    const later = global.setTimeout;
    const KEY = Symbol('internal');
    const HTML_NS = 'http://www.w3.org/1999/xhtml';
    const KINDS = ['subtitles', 'captions', 'descriptions', 'chapters', 'metadata'];
    const DocProto = global.Document.prototype;
    const createElement = DocProto.createElement, createTextNode = DocProto.createTextNode, createFragment = DocProto.createDocumentFragment, createPI = DocProto.createProcessingInstruction;
    const NodeProto = global.Node.prototype;
    const appendChild = NodeProto.appendChild, removeChild = NodeProto.removeChild;
    const setAttribute = global.Element.prototype.setAttribute, getAttribute = global.Element.prototype.getAttribute, hasAttribute = global.Element.prototype.hasAttribute;
    const doc = () => global.document;

    const fire = (target, type) => {
      const event = new global.Event(type);
      evSet(event, 'isTrusted', true);
      target.dispatchEvent(event);
    };
    // TrackEvent (HTML 4.8.11.12).
    class TrackEvent extends global.Event {
      constructor(type, init) {
        if (arguments.length < 1) throw new TypeError("Failed to construct 'TrackEvent': 1 argument required, but only 0 present.");
        super(type, init);
        const track = init && init.track !== undefined ? init.track : null;
        if (track !== null && !(track instanceof TextTrack)) throw new TypeError("Failed to construct 'TrackEvent': Failed to read the 'track' property from 'TrackEventInit': The provided value is not of type '(AudioTrack or TextTrack or VideoTrack)'.");
        Object.defineProperty(this, '_track', { value: track });
      }
      get track() { return this._track; }
    }
    const fireTrack = (target, type, track) => {
      const event = new TrackEvent(type, { track });
      evSet(event, 'isTrusted', true);
      target.dispatchEvent(event);
    };

    // Readiness states (HTML 4.8.11.11.1).
    const NOT_LOADED = 0, LOADING = 1, LOADED = 2, FAILED = 3;

    const trackState = new WeakMap(); // TextTrack -> state
    const cueState = new WeakMap(); // TextTrackCue -> state
    const regionState = new WeakMap(); // VTTRegion -> state
    const mediaState = new WeakMap(); // media element -> state
    const elementTrack = new WeakMap(); // <track> -> TextTrack
    const T = t => trackState.get(t);
    const C = c => { const s = cueState.get(c); if (!s) throw new TypeError('Illegal invocation'); return s; };
    let cueCounter = 0;

    // ----- Lists ----------------------------------------------------------------------------
    function setIndexed(obj, items, old) {
      for (let i = items.length; i < old; i++) delete obj[i];
      for (let i = 0; i < items.length; i++) Object.defineProperty(obj, i, { value: items[i], enumerable: true, configurable: true, writable: false });
    }

    class TextTrackCueList {
      constructor(token) { if (token !== KEY) throw new TypeError('Illegal constructor'); this._items = []; Object.defineProperty(this, '_items', { enumerable: false }); }
      get length() { return this._items.length; }
      getCueById(id) { id = String(id); if (id === '') return null; return this._items.find(c => C(c).id === id) || null; }
      _set(items) { const old = this._items.length; this._items = items.slice(); setIndexed(this, this._items, old); }
      *[Symbol.iterator]() { yield* this._items; }
    }

    class TextTrackList extends global.EventTarget {
      constructor(token) { if (token !== KEY) throw new TypeError('Illegal constructor'); super(); this._items = []; Object.defineProperty(this, '_items', { enumerable: false }); }
      get length() { return this._items.length; }
      getTrackById(id) { id = String(id); return this._items.find(t => t.id === id) || null; }
      _set(items) { const old = this._items.length; this._items = items.slice(); setIndexed(this, this._items, old); }
      *[Symbol.iterator]() { yield* this._items; }
    }
    defineHandlers(TextTrackList.prototype, ['change', 'addtrack', 'removetrack']);

    // ----- TextTrack ------------------------------------------------------------------------
    class TextTrack extends global.EventTarget {
      constructor(token, init) {
        if (token !== KEY) throw new TypeError('Illegal constructor');
        super();
        trackState.set(this, {
          kind: init.kind, label: init.label || '', language: init.language || '', mode: init.mode || 'disabled',
          el: init.el || null, media: null, cues: [], active: [], cueList: new TextTrackCueList(KEY), activeList: new TextTrackCueList(KEY),
          readiness: init.readiness || NOT_LOADED, gen: 0, cueChanged: false,
        });
      }
      get kind() { const s = T(this); return s.el ? trackKind(s.el) : s.kind; }
      get label() { const s = T(this); return s.el ? (getAttribute.call(s.el, 'label') || '') : s.label; }
      get language() { const s = T(this); return s.el ? (getAttribute.call(s.el, 'srclang') || '') : s.language; }
      get id() { const s = T(this); return s.el ? (getAttribute.call(s.el, 'id') || '') : ''; }
      get inBandMetadataTrackDispatchType() { return ''; }
      get mode() { return T(this).mode; }
      set mode(v) {
        v = String(v);
        if (v !== 'disabled' && v !== 'hidden' && v !== 'showing') return;
        setMode(this, v);
      }
      get cues() { const s = T(this); if (s.mode === 'disabled') return null; s.cueList._set(s.cues); return s.cueList; }
      get activeCues() { const s = T(this); if (s.mode === 'disabled') return null; s.activeList._set(s.active); return s.activeList; }
      addCue(cue) {
        if (!(cue instanceof TextTrackCue)) throw new TypeError("Failed to execute 'addCue' on 'TextTrack': parameter 1 is not of type 'TextTrackCue'.");
        const c = C(cue);
        if (c.track) removeCueFrom(c.track, cue);
        addCueTo(this, cue);
      }
      removeCue(cue) {
        if (!(cue instanceof TextTrackCue)) throw new TypeError("Failed to execute 'removeCue' on 'TextTrack': parameter 1 is not of type 'TextTrackCue'.");
        if (C(cue).track !== this) throw new global.DOMException("Failed to execute 'removeCue' on 'TextTrack': The specified cue is not listed in the TextTrack's list of cues.", 'NotFoundError');
        removeCueFrom(this, cue);
      }
    }
    defineHandlers(TextTrack.prototype, ['cuechange']);

    // The text track cue order (HTML 4.8.11.11.1): start time, then end time
    // (later first), then the order they were added in.
    const cueOrder = (a, b) => { const x = C(a), y = C(b); return x.start - y.start || y.end - x.end || x.order - y.order; };
    function addCueTo(track, cue) {
      const s = T(track), c = C(cue);
      c.track = track;
      c.order = ++cueCounter;
      s.cues.push(cue);
      s.cues.sort(cueOrder);
      cuesChanged(track);
    }
    function removeCueFrom(track, cue) {
      const s = T(track), c = C(cue);
      const i = s.cues.indexOf(cue);
      if (i >= 0) s.cues.splice(i, 1);
      const a = s.active.indexOf(cue);
      if (a >= 0) { s.active.splice(a, 1); s.cueChanged = true; }
      c.track = null;
      c.active = false;
      cuesChanged(track);
    }
    // The track's lists are live: they change as its cues do.
    const syncLists = s => { s.cueList._set(s.cues); s.activeList._set(s.active); };
    function cuesChanged(track) {
      const s = T(track);
      syncLists(s);
      if (s.media) {
        if (!mediaField(s.media, 2)) tick(s.media);
        scheduleUpdate(s.media);
      }
    }
    function cueEdited(cue) {
      const c = cueState.get(cue);
      if (!c) return;
      c.version++;
      if (c.track) {
        const s = T(c.track);
        s.cues.sort(cueOrder);
        syncLists(s);
        if (s.media) scheduleUpdate(s.media);
      }
    }

    // A track's mode changed (HTML 4.8.11.11.5, the `mode` setter and 4.8.11.11.3).
    function setMode(track, mode) {
      const s = T(track);
      if (s.mode === mode) return;
      s.mode = mode;
      if (mode === 'disabled') {
        for (const cue of s.active) C(cue).active = false;
        s.active = [];
        syncLists(s);
      }
      if (s.el && !s.media) ensureMedia(s.el);
      if (s.el && mode !== 'disabled') startTrackProcessing(track);
      const media = s.media;
      if (media) {
        const ms = mediaState.get(media);
        if (!ms.changePending) {
          ms.changePending = true;
          later(() => { ms.changePending = false; fire(ms.list, 'change'); }, 0);
        }
        if (mode !== 'disabled' && !mediaField(media, 2)) tick(media);
        scheduleUpdate(media);
      }
    }

    // ----- Cues -----------------------------------------------------------------------------
    const checkDouble = (v, what) => {
      v = Number(v);
      if (!Number.isFinite(v)) throw new TypeError(`Failed to set the '${what}' property: The provided double value is non-finite.`);
      return v;
    };
    class TextTrackCue extends global.EventTarget {
      constructor() { throw new TypeError('Illegal constructor'); }
      get track() { return C(this).track; }
      get id() { return C(this).id; }
      set id(v) { C(this).id = String(v); cueEdited(this); }
      get startTime() { return C(this).start; }
      set startTime(v) { C(this).start = checkDouble(v, 'startTime'); cueEdited(this); }
      get endTime() { return C(this).end; }
      set endTime(v) { C(this).end = Number(v); cueEdited(this); }
      get pauseOnExit() { return C(this).pauseOnExit; }
      set pauseOnExit(v) { C(this).pauseOnExit = !!v; }
    }
    defineHandlers(TextTrackCue.prototype, ['enter', 'exit']);

    const settingDefaults = () => ({ region: null, vertical: '', snapToLines: true, line: 'auto', lineAlign: 'start', position: 'auto', positionAlign: 'auto', size: 100, align: 'center' });
    // VTTCue (WebVTT 6.1). A function, so that it can make a TextTrackCue
    // whose own constructor refuses.
    function VTTCue(startTime, endTime, text) {
      if (!new.target) throw new TypeError("Failed to construct 'VTTCue': Please use the 'new' operator.");
      if (arguments.length < 3) throw new TypeError(`Failed to construct 'VTTCue': 3 arguments required, but only ${arguments.length} present.`);
      const start = checkDouble(startTime, 'startTime');
      const self = Reflect.construct(global.EventTarget, [], new.target);
      cueState.set(self, Object.assign(settingDefaults(), { id: '', start, end: Number(endTime), pauseOnExit: false, track: null, text: String(text), order: 0, active: false, version: 0 }));
      return self;
    }
    Object.setPrototypeOf(VTTCue, TextTrackCue);
    VTTCue.prototype = Object.create(TextTrackCue.prototype, { constructor: { value: VTTCue, writable: true, configurable: true } });
    const enumSetter = (name, values) => ({
      get() { return C(this)[name]; },
      set(v) { v = String(v); if (values.includes(v)) { C(this)[name] = v; cueEdited(this); } },
    });
    const lineOrPosition = (name, range) => ({
      get() { return C(this)[name]; },
      set(v) {
        let value;
        if (typeof v === 'string' && !(v === 'auto')) throw new TypeError(`Failed to set the '${name}' property on 'VTTCue': The provided value '${v}' is not a valid enum value of type ${name === 'line' ? 'LineAndPositionSetting' : 'AutoKeyword'}.`);
        if (v === 'auto') value = 'auto';
        else {
          value = Number(v);
          if (!Number.isFinite(value)) throw new TypeError(`Failed to set the '${name}' property on 'VTTCue': The provided double value is non-finite.`);
          if (range && (value < 0 || value > 100)) throw new global.DOMException(`Failed to set the '${name}' property on 'VTTCue': The value provided (${value}) is outside the range [0, 100].`, 'IndexSizeError');
        }
        C(this)[name] = value;
        cueEdited(this);
      },
    });
    const vttMembers = {
      region: {
        get() { return C(this).region; },
        set(v) {
          if (v !== null && !(v instanceof VTTRegion)) throw new TypeError("Failed to set the 'region' property on 'VTTCue': The provided value is not of type 'VTTRegion'.");
          C(this).region = v; cueEdited(this);
        },
      },
      vertical: enumSetter('vertical', ['', 'rl', 'lr']),
      snapToLines: { get() { return C(this).snapToLines; }, set(v) { C(this).snapToLines = !!v; cueEdited(this); } },
      line: lineOrPosition('line', false),
      lineAlign: enumSetter('lineAlign', ['start', 'center', 'end']),
      position: lineOrPosition('position', true),
      positionAlign: enumSetter('positionAlign', ['line-left', 'center', 'line-right', 'auto']),
      size: {
        get() { return C(this).size; },
        set(v) {
          v = Number(v);
          if (!Number.isFinite(v)) throw new TypeError("Failed to set the 'size' property on 'VTTCue': The provided double value is non-finite.");
          if (v < 0 || v > 100) throw new global.DOMException(`Failed to set the 'size' property on 'VTTCue': The value provided (${v}) is outside the range [0, 100].`, 'IndexSizeError');
          C(this).size = v; cueEdited(this);
        },
      },
      align: enumSetter('align', ['start', 'center', 'end', 'left', 'right']),
      text: { get() { return C(this).text; }, set(v) { C(this).text = String(v); cueEdited(this); } },
    };
    for (const [k, d] of Object.entries(vttMembers)) Object.defineProperty(VTTCue.prototype, k, Object.assign(d, { enumerable: true, configurable: true }));
    Object.defineProperty(VTTCue.prototype, 'getCueAsHTML', {
      value: function getCueAsHTML() { const c = C(this); return cueFragment(JSON.parse(vtt.cueText(c.text)), doc()); },
      writable: true, enumerable: true, configurable: true,
    });
    for (const C2 of [TextTrackCue, VTTCue]) Object.defineProperty(C2.prototype, Symbol.toStringTag, { value: C2.name, configurable: true });

    // The WebVTT cue text DOM construction rules (WebVTT 6.5).
    const pad = (n, w) => String(n).padStart(w, '0');
    function timestampText(t) {
      const ms = Math.round(t * 1000);
      const h = Math.floor(ms / 3600000), m = Math.floor(ms / 60000) % 60, s = Math.floor(ms / 1000) % 60;
      return `${pad(h, 2)}:${pad(m, 2)}:${pad(s, 2)}.${pad(ms % 1000, 3)}`;
    }
    function cueFragment(nodes, d) {
      const frag = createFragment.call(d);
      const build = (parent, list) => {
        for (const n of list) {
          if (typeof n === 'string') { appendChild.call(parent, createTextNode.call(d, n)); continue; }
          if (n.t !== undefined) { appendChild.call(parent, createPI.call(d, 'timestamp', timestampText(n.t))); continue; }
          const tag = n.n === 'c' || n.n === 'v' || n.n === 'lang' ? 'span' : n.n;
          const el = createElement.call(d, tag);
          if (n.c.length) setAttribute.call(el, 'class', n.c.join(' '));
          if (n.n === 'v') setAttribute.call(el, 'title', n.a || '');
          if (n.n === 'lang') setAttribute.call(el, 'lang', n.l || '');
          build(el, n.k);
          appendChild.call(parent, el);
        }
      };
      build(frag, nodes);
      return frag;
    }

    // ----- VTTRegion (WebVTT 6.2) -----------------------------------------------------------
    const R = r => { const s = regionState.get(r); if (!s) throw new TypeError('Illegal invocation'); return s; };
    class VTTRegion {
      constructor() { regionState.set(this, { id: '', width: 100, lines: 3, ax: 0, ay: 100, vx: 0, vy: 100, scroll: '' }); }
      get id() { return R(this).id; }
      set id(v) { R(this).id = String(v); }
      get lines() { return R(this).lines; }
      set lines(v) { v = Number(v); R(this).lines = Number.isFinite(v) ? (Math.trunc(v) % 4294967296 + 4294967296) % 4294967296 : 0; }
      get scroll() { return R(this).scroll; }
      set scroll(v) { v = String(v); if (v === '' || v === 'up') R(this).scroll = v; }
    }
    for (const [name, key] of [['width', 'width'], ['regionAnchorX', 'ax'], ['regionAnchorY', 'ay'], ['viewportAnchorX', 'vx'], ['viewportAnchorY', 'vy']]) {
      Object.defineProperty(VTTRegion.prototype, name, {
        get() { return R(this)[key]; },
        set(v) {
          v = Number(v);
          if (!Number.isFinite(v)) throw new TypeError(`Failed to set the '${name}' property on 'VTTRegion': The provided double value is non-finite.`);
          if (v < 0 || v > 100) throw new global.DOMException(`Failed to set the '${name}' property on 'VTTRegion': The value provided (${v}) is outside the range [0, 100].`, 'IndexSizeError');
          R(this)[key] = v;
        },
        enumerable: true, configurable: true,
      });
    }

    // ----- <track> (HTML 4.8.11.10) ---------------------------------------------------------
    function trackKind(el) {
      const k = getAttribute.call(el, 'kind');
      if (k === null) return 'subtitles';
      const l = k.toLowerCase();
      return KINDS.includes(l) ? l : 'metadata';
    }
    function trackOf(el) {
      let t = elementTrack.get(el);
      if (!t) { t = new TextTrack(KEY, { kind: 'subtitles', el }); elementTrack.set(el, t); }
      return t;
    }
    const isMedia = el => el && el.namespaceURI === HTML_NS && (el.localName === 'video' || el.localName === 'audio');

    // The track element's parent: the media element it belongs to, if any.
    function parentMedia(el) {
      const p = dom.parent(el._id);
      if (p == null || dom.kind(p) !== 1) return null;
      const w = wrap(p);
      return isMedia(w) ? w : null;
    }
    function ensureMedia(el) {
      if (!el) return null;
      const t = elementTrack.get(el);
      if (t && T(t).media) return T(t).media;
      const m = parentMedia(el);
      if (m) syncTracks(m);
      const t2 = elementTrack.get(el);
      return t2 ? T(t2).media : null;
    }

    // Start the track processing model (HTML 4.8.11.11.3), once the mode is
    // hidden or showing and the track is in a media element.
    function startTrackProcessing(track) {
      const s = T(track);
      if (s.el && !s.media) ensureMedia(s.el);
      if (!s.el || s.started || s.mode === 'disabled' || !s.media) return;
      fetchTrack(track);
    }
    function fetchTrack(track) {
      const s = T(track), el = s.el;
      const gen = ++s.gen;
      s.started = true;
      const failed = () => {
        if (gen !== s.gen) return;
        s.readiness = FAILED;
        later(() => fire(el, 'error'), 0);
      };
      // The URL is parsed now, so a blob: URL revoked later still loads
      // (the URL keeps its blob URL entry, URL 4.4).
      const src = getAttribute.call(el, 'src');
      let url = null;
      if (src !== null && src !== '') { try { url = new global.URL(src, el.baseURI); } catch (e) { url = null; } }
      const blob = url && url.protocol === 'blob:' ? blobText(url.href) : null;
      // "Await a stable state", then the readiness is loading (HTML 4.8.11.11.3).
      global.queueMicrotask(() => {
        if (gen !== s.gen) return;
        s.readiness = LOADING;
        if (!url) { failed(); return; }
        s.url = url.href;
        // A potential-CORS request with the same-origin fallback flag (the
        // media element's crossorigin attribute, HTML 2.5.4).
        const media = s.media;
        const co = media ? getAttribute.call(media, 'crossorigin') : null;
        const mode = co === null ? 'same-origin' : 'cors';
        const credentials = co === null || co.toLowerCase() === 'use-credentials' ? 'include' : 'same-origin';
        const done = r => {
          if (gen !== s.gen) return;
          if (!r || r.error || r.opaque || !(r.status === 0 && /^(data|blob):/.test(url.href) || (r.status >= 200 && r.status < 300))) { failed(); return; }
          const json = vtt.parse(r.body || '');
          if (json === null) { failed(); return; }
          const file = JSON.parse(json);
          const regions = file.regions.map(r2 => {
            const region = new VTTRegion();
            Object.assign(regionState.get(region), { id: r2.id, width: r2.width, lines: r2.lines, ax: r2.anchor[0], ay: r2.anchor[1], vx: r2.viewport[0], vy: r2.viewport[1], scroll: r2.scroll ? 'up' : '' });
            return region;
          });
          s.styles = file.styles;
          for (const c of file.cues) {
            const cue = new VTTCue(c.start, c.end, c.text);
            Object.assign(cueState.get(cue), { id: c.id, region: c.region === null ? null : regions[c.region], vertical: c.vertical, line: c.line, snapToLines: c.snapToLines, lineAlign: c.lineAlign, position: c.position, positionAlign: c.positionAlign, size: c.size, align: c.align });
            const cs = cueState.get(cue);
            cs.track = track;
            cs.order = ++cueCounter;
            s.cues.push(cue);
          }
          s.cues.sort(cueOrder);
          syncLists(s);
          s.readiness = LOADED;
          fire(el, 'load');
          if (s.media) {
            if (!mediaField(s.media, 2)) tick(s.media);
            scheduleUpdate(s.media);
          }
        };
        // A blob: URL is this page's own (File API 3.5).
        if (url.protocol === 'blob:') later(() => done(blob === null ? { error: 'revoked' } : { status: 200, body: blob }), 0);
        else networkRequest('GET', url.href, [], [null, false], done, mode, credentials);
      });
    }
    // The track element's src changed (HTML 4.8.11.10): its cues go, and a
    // track that is being or was loaded loads again.
    function srcChanged(el) {
      ensureMedia(el);
      const t = elementTrack.get(el);
      if (!t) return;
      const s = T(t);
      const src = getAttribute.call(el, 'src');
      let newUrl = null;
      if (src !== null && src !== '') { try { newUrl = new global.URL(src, el.baseURI).href; } catch (e) { newUrl = null; } }
      if (s.started && newUrl !== null && newUrl === s.url && (s.readiness === LOADED || s.readiness === LOADING)) return;
      for (const cue of s.cues) { const c = C(cue); c.track = null; c.active = false; }
      if (s.cues.length || s.active.length) { s.cues = []; s.active = []; syncLists(s); if (s.media) scheduleUpdate(s.media); }
      s.styles = null;
      if (s.started) {
        const wasLoading = s.readiness === LOADING;
        s.gen++;
        if (wasLoading) {
          s.readiness = FAILED;
          later(() => fire(el, 'error'), 0);
        }
        if (s.mode !== 'disabled' && s.media) {
          if (!wasLoading || newUrl !== null) fetchTrack(t);
          else s.url = null;
        } else {
          s.readiness = NOT_LOADED;
          s.started = false;
        }
      }
    }

    // ----- Media elements -------------------------------------------------------------------
    function stateOf(media) {
      let ms = mediaState.get(media);
      if (!ms) {
        ms = { list: new TextTrackList(KEY), tracks: [], own: [], lastTime: 0, seeked: false, poster: mediaField(media, 2) && mediaField(media, 5) === 0, selected: false, selectQueued: false, changePending: false, updateQueued: false, ticking: false, overlay: null, sig: '' };
        mediaState.set(media, ms);
      }
      return ms;
    }
    // Bring the list of text tracks in step with the media element's <track>
    // children (HTML 4.8.11.10: a track element's parent changes), firing
    // addtrack and removetrack.
    function syncTracks(media) {
      const ms = stateOf(media);
      const now = [];
      for (const cid of dom.children(media._id)) {
        if (dom.kind(cid) !== 1) continue;
        const c = wrap(cid);
        if (c.localName === 'track' && c.namespaceURI === HTML_NS) now.push(trackOf(c));
      }
      const before = ms.tracks;
      if (now.length === before.length && now.every((t, i) => t === before[i])) return ms;
      ms.tracks = now;
      ms.list._set(now.concat(ms.own));
      for (const t of before) {
        if (now.includes(t)) continue;
        const s = T(t);
        if (s.media === media) {
          s.media = null;
          for (const cue of s.active) C(cue).active = false;
          s.active = [];
          syncLists(s);
        }
        later(() => fireTrack(ms.list, 'removetrack', t), 0);
        scheduleUpdate(media);
      }
      for (const t of now) {
        if (before.includes(t)) continue;
        T(t).media = media;
        later(() => fireTrack(ms.list, 'addtrack', t), 0);
        queueSelection(media);
        startTrackProcessing(t);
        scheduleUpdate(media);
      }
      return ms;
    }
    // "Honor user preferences for automatic text track selection" (HTML
    // 4.8.11.11.2), queued when a track element's track joins the list.
    function runSelection(media) {
      const ms = stateOf(media);
      ms.selectQueued = false;
      if (ms.selected) return;
      ms.selected = true;
      const tracks = ms.list._items;
      const pick = kinds => {
        const candidates = tracks.filter(t => kinds.includes(t.kind) && T(t).mode === 'disabled');
        if (!candidates.length || tracks.some(t => kinds.includes(t.kind) && T(t).mode === 'showing')) return;
        const choice = candidates.find(t => T(t).el && hasAttribute.call(T(t).el, 'default'));
        if (choice) setMode(choice, 'showing');
      };
      pick(['subtitles', 'captions']);
      pick(['descriptions']);
      for (const t of tracks) {
        const s = T(t);
        if ((t.kind === 'chapters' || t.kind === 'metadata') && s.el && hasAttribute.call(s.el, 'default') && s.mode === 'disabled') setMode(t, 'hidden');
      }
    }
    function queueSelection(media) {
      const ms = stateOf(media);
      if (ms.selected || ms.selectQueued) return;
      ms.selectQueued = true;
      later(() => runSelection(media), 0);
    }

    function scheduleUpdate(media) {
      const ms = stateOf(media);
      if (ms.updateQueued) return;
      ms.updateQueued = true;
      later(() => { ms.updateQueued = false; timeMarchesOn(media, false); }, 0);
    }
    // While playing, look at the clock often enough for cues to come and go
    // on time (the media element's own timeupdate is every 250 ms).
    function tick(media) {
      const ms = stateOf(media);
      if (ms.ticking) return;
      ms.ticking = true;
      const step = () => {
        if (mediaField(media, 2) || !ms.list._items.some(t => T(t).mode !== 'disabled' && T(t).cues.length)) { ms.ticking = false; return; }
        timeMarchesOn(media, true);
        later(step, 40);
      };
      later(step, 40);
    }

    // Time marches on (HTML 4.8.11.8).
    function timeMarchesOn(media, normal) {
      const ms = stateOf(media);
      const now = mediaField(media, 5);
      const last = ms.lastTime;
      normal = normal && !ms.seeked && !mediaField(media, 2) && now >= last;
      if (ms.poster && !normal) {
        // Nothing has played or been sought yet (the show poster flag): no cue is
        // active, but the display follows the tracks' modes.
        render(media);
        return;
      }
      ms.seeked = false;
      ms.lastTime = now;
      const tracks = ms.list._items.filter(t => T(t).mode !== 'disabled');
      const current = [], other = [], missed = [];
      for (const t of tracks) {
        for (const cue of T(t).cues) {
          const c = C(cue);
          if (c.start <= now && c.end > now && !ms.unloaded) current.push(cue);
          else {
            other.push(cue);
            if (normal && c.start >= last && c.start < now && c.end <= now) missed.push(cue);
          }
        }
      }
      const changed = tracks.some(t => T(t).cueChanged);
      if (!changed && current.every(c => C(c).active) && other.every(c => !C(c).active) && !missed.length) { render(media); return; }
      if (normal && other.some(c => C(c).pauseOnExit && (C(c).active || missed.includes(c)))) mediaPause(media);
      const events = [];
      for (const cue of missed) { events.push([C(cue).start, cue, 'enter']); events.push([Math.max(C(cue).start, C(cue).end), cue, 'exit']); }
      for (const cue of other) if (C(cue).active && !missed.includes(cue)) events.push([Math.max(C(cue).start, C(cue).end), cue, 'exit']);
      for (const cue of current) if (!C(cue).active) events.push([C(cue).start, cue, 'enter']);
      const trackIndex = t => ms.list._items.indexOf(t);
      events.sort((a, b) => a[0] - b[0] || trackIndex(C(a[1]).track) - trackIndex(C(b[1]).track) || cueOrder(a[1], b[1]) || (a[2] === b[2] ? 0 : a[2] === 'enter' ? -1 : 1));
      const affected = new Set();
      for (const e of events) affected.add(C(e[1]).track);
      for (const t of tracks) if (T(t).cueChanged) { affected.add(t); T(t).cueChanged = false; }
      const affectedList = [...affected].filter(Boolean).sort((a, b) => trackIndex(a) - trackIndex(b));
      later(() => {
        for (const [, cue, type] of events) fire(cue, type);
        for (const t of affectedList) {
          fire(t, 'cuechange');
          const el = T(t).el;
          if (el) fire(el, 'cuechange');
        }
      }, 0);
      for (const cue of other) C(cue).active = false;
      for (const cue of current) C(cue).active = true;
      for (const t of tracks) { const s = T(t); s.active = s.cues.filter(c => C(c).active); syncLists(s); }
      render(media);
    }

    // ----- Display (WebVTT 7) ---------------------------------------------------------------
    const RTL = /[֐-ࣿיִ-﷿ﹰ-ﻼ]|\ud802[\udc00-\udfff]|\ud83a[\udc00-\udfff]/;
    const LTR = /[A-Za-zÀ-ʸͰ-֏ऀ-῿Ⰰ-﬜Ａ-ｚ]/;
    // The base direction: that of the first strong character (unicode-bidi: plaintext).
    function baseRtl(text) {
      for (const ch of text.replace(/<[^>]*>/g, '')) {
        if (RTL.test(ch)) return true;
        if (LTR.test(ch)) return false;
      }
      return false;
    }
    // The computed position and position alignment (WebVTT 3.1).
    function computedPosition(c, rtl) {
      if (c.position !== 'auto') return c.position;
      switch (c.align) {
        case 'left': return 0;
        case 'right': return 100;
        case 'start': return rtl ? 100 : 0;
        case 'end': return rtl ? 0 : 100;
        default: return 50;
      }
    }
    function computedPositionAlign(c, rtl) {
      if (c.positionAlign !== 'auto') return c.positionAlign;
      switch (c.align) {
        case 'left': return 'line-left';
        case 'right': return 'line-right';
        case 'start': return rtl ? 'line-right' : 'line-left';
        case 'end': return rtl ? 'line-left' : 'line-right';
        default: return 'center';
      }
    }
    function hasTimestamps(nodes) {
      for (const n of nodes) {
        if (typeof n === 'string') continue;
        if (n.t !== undefined) return true;
        if (n.k && hasTimestamps(n.k)) return true;
      }
      return false;
    }
    function tsPhase(nodes, now) {
      let mask = 0;
      const walk = list => {
        for (const n of list) {
          if (typeof n === 'string') continue;
          if (n.t !== undefined) { if (n.t <= now) mask++; continue; }
          if (n.k) walk(n.k);
        }
      };
      walk(nodes);
      return mask;
    }
    // The cue's text as elements of the overlay: the WebVTT node names, so
    // that `::cue(v[voice=...])` and the like match them.
    function cueNodes(parent, nodes, d, timeState, trackAttr) {
      for (const n of nodes) {
        if (typeof n === 'string') { appendChild.call(parent, createTextNode.call(d, n)); continue; }
        if (n.t !== undefined) { if (timeState) timeState.lastTs = n.t; continue; }
        const el = createElement.call(d, n.n);
        setAttribute.call(el, 'part', 'cue-node');
        if (trackAttr !== undefined) setAttribute.call(el, 'x-slop-track', trackAttr);
        if (n.c.length) setAttribute.call(el, 'class', n.c.join(' '));
        if (n.n === 'v') setAttribute.call(el, 'voice', n.a || '');
        if (n.l) setAttribute.call(el, 'lang', n.l);
        if (timeState && timeState.hasTs) {
          if (timeState.lastTs !== null && timeState.lastTs > timeState.now) setAttribute.call(el, 'x-slop-future', '');
          else setAttribute.call(el, 'x-slop-past', '');
        }
        cueNodes(el, n.k, d, timeState, trackAttr);
        appendChild.call(parent, el);
      }
    }
    const LINE = 5; // a line of cue text: 5vh (WebVTT 7.4: font 5vh)
    const boundingRect = global.Element.prototype.getBoundingClientRect;
    // The video's rendering area (WebVTT 7.1): its box, less the bars that
    // letterbox the picture.
    function areaSize(media) {
      const r = boundingRect.call(media);
      let w = r.width, h = r.height;
      const vw = mediaField(media, 7), vh = mediaField(media, 8);
      if (vw > 0 && vh > 0 && w > 0 && h > 0) { const k = Math.min(w / vw, h / vh); w = vw * k; h = vh * k; }
      return [w, h];
    }
    // Videos showing cues, drawn again when the window changes size.
    const overlays = new Set();
    let resizeWatched = false;
    function watchResize() {
      if (resizeWatched) return;
      resizeWatched = true;
      global.addEventListener('resize', () => { for (const m of overlays) render(m); });
    }
    function sanitizeVttUrls(decls) {
      return decls.replace(/url\(\s*(?:"([^"]*)"|'([^']*)'|([^)\s]+))\s*\)/gi, (m, a, b, c) => {
        const u = (a !== undefined ? a : b !== undefined ? b : c || '').trim();
        return /^data:/i.test(u) ? m : 'url("about:invalid")';
      });
    }
    function rewriteVttSelector(sel, scope) {
      sel = sel.trim();
      const idx = sel.indexOf('::cue');
      if (idx < 0) return null;
      const prefix = sel.slice(0, idx).trim();
      const rest = sel.slice(idx);
      // WebVTT §7.2: embedded STYLE selectors match a hypothetical document
      // with a single empty element having no name, no namespace, no attrs.
      if (prefix !== '' && prefix !== '*' && prefix !== '*|*' && prefix !== '|*') {
        const notMatch = /^:not\(\s*([^()]+)\s*\)$/.exec(prefix);
        if (!notMatch) return null;
        const inner = notMatch[1].trim();
        // :not(|*) or :not(*|*) or :not(*) does NOT match the nameless, null-ns element.
        if (inner === '*' || inner === '*|*' || inner === '|*' || /[\s>+~]/.test(inner)) return null;
        if (!/^[a-zA-Z_-][a-zA-Z0-9_-]*$/.test(inner)) return null;
      }
      if (/^::cue-region\s*\(/.test(rest)) return scope + '[part~="cue-region"]:is(' + rest.slice(rest.indexOf('(') + 1);
      if (/^::cue-region\s*$/.test(rest)) return scope + '[part~="cue-region"]';
      if (/^::cue\s*\(/.test(rest)) return scope + '[part~="cue-node"]:is(' + rest.slice(rest.indexOf('(') + 1);
      if (/^::cue\s*$/.test(rest)) return scope + '[part~="cue"]';
      return null;
    }
    function rewriteVttCss(css, trackIdx) {
      const scope = `[x-slop-track="${trackIdx}"]`;
      const src = css.replace(/\/\*[\s\S]*?\*\//g, '');
      let out = '', i = 0, n = src.length;
      const skipWs = () => { while (i < n && /\s/.test(src[i])) i++; };
      const readUntil = (stops) => {
        let s = '', depth = 0, q = '';
        while (i < n) {
          const ch = src[i];
          if (q) { s += ch; i++; if (ch === '\\' && i < n) { s += src[i++]; } else if (ch === q) q = ''; continue; }
          if (ch === '"' || ch === "'") { q = ch; s += ch; i++; continue; }
          if (ch === '(' || ch === '[') { depth++; s += ch; i++; continue; }
          if (ch === ')' || ch === ']') { if (depth > 0) depth--; s += ch; i++; continue; }
          if (depth === 0 && stops.includes(ch)) break;
          s += ch; i++;
        }
        return s;
      };
      const parseBlock = () => {
        let res = '';
        while (i < n) {
          skipWs();
          if (i >= n) break;
          if (src[i] === '}') { i++; break; }
          if (src[i] === '@') {
            const head = readUntil(['{', ';']);
            if (i < n && src[i] === ';') {
              i++;
              if (!/^@(?:import|namespace)\b/i.test(head.trim())) res += head + ';';
            } else if (i < n && src[i] === '{') {
              i++;
              const inner = parseBlock();
              if (/^@(?:media|supports|layer)\b/i.test(head.trim())) res += head + '{' + inner + '}';
            }
          } else {
            const selText = readUntil(['{', '}']);
            if (i >= n || src[i] !== '{') { if (i < n && src[i] === '}') i++; break; }
            i++;
            const body = readUntil(['}']);
            if (i < n && src[i] === '}') i++;
            // Split selector list by top-level commas.
            const sels = [];
            let cur = '', d = 0, q = '';
            for (let k = 0; k < selText.length; k++) {
              const ch = selText[k];
              if (q) { cur += ch; if (ch === '\\' && k + 1 < selText.length) cur += selText[++k]; else if (ch === q) q = ''; continue; }
              if (ch === '"' || ch === "'") { q = ch; cur += ch; continue; }
              if (ch === '(' || ch === '[') { d++; cur += ch; continue; }
              if (ch === ')' || ch === ']') { if (d > 0) d--; cur += ch; continue; }
              if (d === 0 && ch === ',') { sels.push(cur); cur = ''; continue; }
              cur += ch;
            }
            if (cur.trim()) sels.push(cur);
            const rewritten = sels.map(s => rewriteVttSelector(s, scope)).filter(Boolean);
            if (rewritten.length) res += rewritten.join(', ') + '{' + sanitizeVttUrls(body) + '}';
          }
        }
        return res;
      };
      out = parseBlock();
      return out;
    }
    function render(media) {
      try { renderInner(media); } catch (e) { global.console.error('texttrack render: ' + (e && e.stack || e)); }
    }
    function renderInner(media) {
      if (media.localName !== 'video') return;
      const ms = stateOf(media);
      const showing = ms.list._items.filter(t => T(t).mode === 'showing' && (t.kind === 'subtitles' || t.kind === 'captions'));
      const cues = [];
      for (const t of showing) for (const cue of T(t).active) cues.push(cue);
      const now = mediaField(media, 5);
      const parsedNodes = new Map();
      const [aw, ah] = cues.length ? areaSize(media) : [0, 0];
      const sig = cues.map(cue => {
        const c = C(cue);
        let ph = 0;
        if (c.text.includes('<')) {
          const nodes = JSON.parse(vtt.cueText(c.text));
          parsedNodes.set(cue, nodes);
          if (hasTimestamps(nodes)) ph = tsPhase(nodes, now);
        }
        return c.order + ':' + c.version + ':' + ph;
      }).join(',') + '|' + showing.map(t => (T(t).styles || []).length).join(',') + '|' + Math.round(ah);
      if (sig === ms.sig) return;
      if (cues.length && !(ah > 0)) {
        // Not laid out yet: look again soon.
        ms.sig = '';
        if (!ms.retry) ms.retry = later(() => { ms.retry = 0; render(media); }, 100);
        return;
      }
      overlays.add(media);
      watchResize();
      ms.sig = sig;
      const d = media.ownerDocument || doc();
      if (!ms.overlay) {
        if (!cues.length) return;
        markShadow();
        const rootId = dom.shadowRoot(media._id) != null ? dom.shadowRoot(media._id) : dom.attachShadow(media._id);
        const root = wrap(rootId);
        root._mode = 'closed';
        ms.overlay = { root, box: null };
      }
      const { root } = ms.overlay;
      while (root.firstChild) removeChild.call(root, root.firstChild);
      if (!cues.length) { overlays.delete(media); ms.stacks = null; return; }
      const box = createElement.call(d, 'div');
      setAttribute.call(box, 'x-slop-cue', 'overlay');
      // WebVTT 7.4: the text is 5vh, a twentieth of the video's height.
      setAttribute.call(box, 'style', `font-size: ${(ah * 0.05).toFixed(2)}px;`);
      // Percentages of the height, as percentages of the width.
      const ofWidth = ah / aw;
      for (let ti = 0; ti < showing.length; ti++) {
        for (const css of T(showing[ti]).styles || []) {
          const st = createElement.call(d, 'style');
          appendChild.call(st, createTextNode.call(d, rewriteVttCss(css, ti)));
          appendChild.call(root, st);
        }
      }
      appendChild.call(root, box);
      const groups = new Map();
      const regions = new Map();
      const renderedCues = [];
      // A cue's box and where it goes.
      const describe = cue => {
        const c = C(cue);
        const ti = showing.indexOf(c.track);
        const trackAttr = String(ti >= 0 ? ti : 0);
        const rtl = baseRtl(c.text);
        const pos = computedPosition(c, rtl), palign = computedPositionAlign(c, rtl);
        const vertical = c.vertical !== '';
        const maxSize = palign === 'line-left' ? 100 - pos : palign === 'line-right' ? pos : pos <= 50 ? pos * 2 : (100 - pos) * 2;
        const size = Math.min(c.size, maxSize);
        const along = palign === 'line-left' ? pos : palign === 'center' ? pos - size / 2 : pos - size;
        const el = createElement.call(d, 'div');
        setAttribute.call(el, 'x-slop-cue', 'cue');
        setAttribute.call(el, 'part', 'cue cue-node');
        setAttribute.call(el, 'x-slop-track', trackAttr);
        if (c.id) setAttribute.call(el, 'id', c.id);
        if (c.track && c.track.language) setAttribute.call(el, 'lang', c.track.language);
        const bg = createElement.call(d, 'span');
        setAttribute.call(bg, 'x-slop-cue', 'bg');
        setAttribute.call(bg, 'part', 'cue cue-node');
        setAttribute.call(bg, 'x-slop-track', trackAttr);
        if (c.id) setAttribute.call(bg, 'id', c.id);
        if (c.track && c.track.language) setAttribute.call(bg, 'lang', c.track.language);
        const nodes = parsedNodes.get(cue) || JSON.parse(vtt.cueText(c.text));
        cueNodes(bg, nodes, d, { now, hasTs: hasTimestamps(nodes), lastTs: null }, trackAttr);
        appendChild.call(el, bg);
        const align = { start: 'start', end: 'end', left: 'left', right: 'right' }[c.align] || 'center';
        let style = `direction: ${rtl ? 'rtl' : 'ltr'}; text-align: ${align}; writing-mode: ${c.vertical === 'rl' ? 'vertical-rl' : c.vertical === 'lr' ? 'vertical-lr' : 'horizontal-tb'};`;
        const region = !vertical && c.region && c.snapToLines && c.line === 'auto' && c.size === 100 ? c.region : null;
        if (region) return { el, style: style + ' position: relative;', region, trackAttr };
        if (!c.snapToLines) {
          // The line is a percentage of the video, the box aligned to it by its line alignment.
          const line = c.line === 'auto' ? 100 : Math.min(Math.max(c.line, 0), 100);
          const shift = c.lineAlign === 'center' ? -50 : c.lineAlign === 'end' ? -100 : 0;
          if (vertical) style += ` position: absolute; top: ${along}%; height: ${size}%; left: ${line}%; transform: translateX(${shift}%);`;
          else style += ` position: absolute; left: ${along}%; width: ${size}%; top: ${line}%; transform: translateY(${shift}%);`;
          return { el, style, vertical };
        }
        // Snap to lines: line n counts lines from the top (from the bottom when
        // negative; for vertical cues from the start side, the right for "rl").
        let line;
        if (c.line === 'auto') line = -(ti + 1);
        else line = Math.floor(c.line + 0.5);
        if (vertical) style += ` position: relative; top: ${along}%; height: ${size}%;`;
        else style += ` position: relative; left: ${along}%; width: ${size}%;`;
        return { el, style, key: (vertical ? c.vertical : 'h') + line, line, vertical: c.vertical };
      };
      for (const cue of cues) {
        const o = describe(cue);
        setAttribute.call(o.el, 'style', o.style);
        if (o.region) {
          let rbox = regions.get(o.region);
          if (!rbox) {
            const r = R(o.region);
            rbox = createElement.call(d, 'div');
            setAttribute.call(rbox, 'x-slop-cue', 'region');
            setAttribute.call(rbox, 'part', 'cue-region');
            setAttribute.call(rbox, 'x-slop-track', o.trackAttr);
            if (r.id) setAttribute.call(rbox, 'id', r.id);
            const h = r.lines * LINE;
            setAttribute.call(rbox, 'style', `width: ${r.width}%; height: ${h}%; left: ${r.vx - r.ax * r.width / 100}%; top: ${r.vy - r.ay * h / 100}%;`);
            appendChild.call(box, rbox);
            regions.set(o.region, rbox);
          }
          appendChild.call(rbox, o.el);
        } else if (o.key === undefined) {
          appendChild.call(box, o.el);
          renderedCues.push({ el: o.el, cue, vertical: !!o.vertical, group: false, fromStart: true });
        } else {
          if (!groups.has(o.key)) groups.set(o.key, { line: o.line, vertical: o.vertical, cues: [] });
          groups.get(o.key).cues.push(cue);
        }
      }
      // A line of cues stacks them away from its line, the first nearest. A cue
      // that stays keeps its place (WebVTT 7.1: its boxes are kept), so the
      // place of one that went stays empty while cues stacked past it show.
      const stacks = new Map();
      for (const [key, g] of groups) {
        const shown = new Set(g.cues);
        const order = (ms.stacks && ms.stacks.get(key) || []).filter(c => cueState.get(c) && C(c).track);
        for (const cue of g.cues) if (!order.includes(cue)) order.push(cue);
        while (order.length && !shown.has(order[order.length - 1])) order.pop();
        stacks.set(key, order);
        const group = createElement.call(d, 'div');
        setAttribute.call(group, 'x-slop-cue', 'lines');
        const fromStart = g.line >= 0, vertical = g.vertical !== '';
        let offset = (fromStart ? g.line : -g.line - 1) * LINE;
        // Above the controls, when the video shows them (WebVTT 7.1: the
        // user interface's boxes are in the output first). They are a band
        // a sixth of the picture high, 6 to 40 of its pixels (media.rs).
        const vh = mediaField(media, 8);
        if (!vertical && !fromStart && hasAttribute.call(media, 'controls') && vh > 0) offset += Math.min(Math.max(Math.floor(vh / 6), 6), 40) / vh * 100;
        let gs;
        if (!vertical) gs = `left: 0; right: 0; ${fromStart ? 'top' : 'bottom'}: ${offset}%; flex-direction: ${fromStart ? 'column' : 'column-reverse'};`;
        else {
          const startSide = g.vertical === 'rl' ? 'right' : 'left', endSide = g.vertical === 'rl' ? 'left' : 'right';
          const towardsEnd = g.vertical === 'rl' ? 'row-reverse' : 'row';
          const towardsStart = g.vertical === 'rl' ? 'row' : 'row-reverse';
          gs = `top: 0; bottom: 0; ${fromStart ? startSide : endSide}: ${offset * ofWidth}%; flex-direction: ${fromStart ? towardsEnd : towardsStart};`;
        }
        setAttribute.call(group, 'style', gs);
        for (const cue of order) {
          const o = describe(cue);
          setAttribute.call(o.el, 'style', o.style + (shown.has(cue) ? '' : ' visibility: hidden;'));
          appendChild.call(group, o.el);
          if (shown.has(cue)) renderedCues.push({ el: o.el, cue, vertical, group: true, fromStart });
        }
        appendChild.call(box, group);
      }
      ms.stacks = stacks;
      // Post-layout bounds & overlap avoidance (WebVTT 7.2).
      if (renderedCues.length) {
        const br = boundingRect.call(box);
        if (br.height > 0 && br.width > 0) {
          const placed = [];
          const overlaps = (t, b, l, r) => placed.some(p => t < p.bottom - 0.5 && b > p.top + 0.5 && l < p.right - 0.5 && r > p.left + 0.5);
          for (const item of renderedCues) {
            const r = boundingRect.call(item.el);
            const h = r.bottom - r.top, w = r.right - r.left;
            if (!(h > 0 && w > 0)) continue;
            if (h > br.height + 0.5 || w > br.width + 0.5) {
              item.el.style.visibility = 'hidden';
              continue;
            }
            let top = r.top - br.top, left = r.left - br.left;
            if (!item.group && !item.vertical) {
              const origTop = Math.min(Math.max(top, 0), br.height - h);
              top = origTop;
              if (overlaps(top, top + h, left, left + w)) {
                let down = top;
                while (down + h <= br.height + 0.5 && overlaps(down, down + h, left, left + w)) {
                  let next = down + 1;
                  for (const p of placed) if (down < p.bottom - 0.5 && down + h > p.top + 0.5 && left < p.right - 0.5 && left + w > p.left + 0.5) next = Math.max(next, p.bottom);
                  down = next;
                }
                let up = top;
                while (up >= -0.5 && overlaps(up, up + h, left, left + w)) {
                  let next = up - 1;
                  for (const p of placed) if (up < p.bottom - 0.5 && up + h > p.top + 0.5 && left < p.right - 0.5 && left + w > p.left + 0.5) next = Math.min(next, p.top - h);
                  up = next;
                }
                const downOk = down + h <= br.height + 0.5 && !overlaps(down, down + h, left, left + w);
                const upOk = up >= -0.5 && !overlaps(up, up + h, left, left + w);
                if (downOk && upOk) top = (down - origTop) <= (origTop - up) ? down : up;
                else if (downOk) top = down;
                else if (upOk) top = up;
                else { item.el.style.visibility = 'hidden'; continue; }
              }
              if (Math.abs(top - (r.top - br.top)) > 0.25) {
                item.el.style.top = top.toFixed(2) + 'px';
                item.el.style.transform = '';
              }
              placed.push({ top, bottom: top + h, left, right: left + w });
            } else if (item.group && !item.vertical) {
              if (overlaps(top, top + h, left, left + w)) {
                let moved = top;
                if (item.fromStart) {
                  while (moved + h <= br.height + 0.5 && overlaps(moved, moved + h, left, left + w)) {
                    let next = moved + 1;
                    for (const p of placed) if (moved < p.bottom - 0.5 && moved + h > p.top + 0.5 && left < p.right - 0.5 && left + w > p.left + 0.5) next = Math.max(next, p.bottom);
                    moved = next;
                  }
                } else {
                  while (moved >= -0.5 && overlaps(moved, moved + h, left, left + w)) {
                    let next = moved - 1;
                    for (const p of placed) if (moved < p.bottom - 0.5 && moved + h > p.top + 0.5 && left < p.right - 0.5 && left + w > p.left + 0.5) next = Math.min(next, p.top - h);
                    moved = next;
                  }
                }
                if (moved < -0.5 || moved + h > br.height + 0.5) {
                  item.el.style.visibility = 'hidden';
                  continue;
                }
                item.el.style.transform = `translateY(${(moved - top).toFixed(2)}px)`;
                top = moved;
              }
              if (top < -0.5 || top + h > br.height + 0.5) {
                item.el.style.visibility = 'hidden';
                continue;
              }
              placed.push({ top, bottom: top + h, left, right: left + w });
            }
          }
        }
      }
    }

    // ----- Hooks for prelude.js -------------------------------------------------------------
    const hooks = {
      TextTrack, TextTrackList, TextTrackCueList, TextTrackCue, VTTCue, VTTRegion, TrackEvent,
      // HTMLTrackElement members.
      trackElement: {
        get track() {
          const t = trackOf(this);
          if (!T(t).media) ensureMedia(this);
          return t;
        },
        get readyState() {
          ensureMedia(this);
          const t = elementTrack.get(this);
          return t ? T(t).readiness : NOT_LOADED;
        },
      },
      // HTMLMediaElement members.
      media: {
        get textTracks() { return syncTracks(this).list; },
        addTextTrack(kind, label = '', language = '') {
          kind = String(kind);
          if (!KINDS.includes(kind)) throw new TypeError(`Failed to execute 'addTextTrack' on 'HTMLMediaElement': The provided value '${kind}' is not a valid enum value of type TextTrackKind.`);
          const ms = syncTracks(this);
          const track = new TextTrack(KEY, { kind, label: String(label), language: String(language), mode: 'hidden', readiness: LOADED });
          T(track).media = this;
          ms.own.push(track);
          ms.list._set(ms.tracks.concat(ms.own));
          later(() => fireTrack(ms.list, 'addtrack', track), 0);
          return track;
        },
        appendChild(child) {
          const oldParent = child && child._kind === 1 ? dom.parent(child._id) : null;
          const r = NodeProto.appendChild.call(this, child);
          if (oldParent != null && oldParent !== this._id) hooks.childrenChanged(oldParent);
          hooks.childrenChanged(this._id);
          return r;
        },
        removeChild(child) {
          const r = NodeProto.removeChild.call(this, child);
          hooks.childrenChanged(this._id);
          return r;
        },
      },
      // A media element's event (media.rs, through __mediaEvent).
      mediaEvent(media, type) {
        let ms = mediaState.get(media);
        if (!ms) {
          if (dom.children(media._id).length) ms = syncTracks(media);
          else if (type === 'play' || type === 'playing' || type === 'seeking' || type === 'seeked') ms = stateOf(media);
          else return;
        }
        switch (type) {
          case 'loadstart': if (!ms.selected) runSelection(media); break;
          // The media element's load algorithm took its media away: no cue is
          // current until there is media again (HTML 4.8.11.5, step 7 of load).
          case 'emptied': ms.unloaded = true; ms.seeked = true; timeMarchesOn(media, false); ms.poster = true; ms.lastTime = 0; ms.seeked = true; break;
          case 'loadedmetadata': if (ms.unloaded) { ms.unloaded = false; ms.seeked = true; timeMarchesOn(media, false); } break;
          case 'seeking': ms.poster = false; ms.seeked = true; ms.stacks = null; break;
          case 'seeked': ms.poster = false; timeMarchesOn(media, false); break;
          case 'play': ms.poster = false; tick(media); timeMarchesOn(media, false); break;
          case 'playing': ms.poster = false; tick(media); timeMarchesOn(media, false); break;
          case 'timeupdate': case 'pause': case 'ended': timeMarchesOn(media, type === 'timeupdate'); break;
          default: break;
        }
      },
      // The children of `parentId` changed: it may be a media element whose tracks changed.
      childrenChanged(parentId) {
        const w = wrap(parentId);
        if (w && isMedia(w) && (mediaState.has(w) || dom.children(parentId).some(c => dom.kind(c) === 1 && wrap(c).localName === 'track'))) syncTracks(w);
      },
      // A track element was taken out of its parent.
      removed(el, oldParent) {
        if (isMedia(oldParent) && mediaState.has(oldParent)) syncTracks(oldParent);
      },
      // An attribute of a track element changed.
      trackAttr(el, name) {
        name = String(name).toLowerCase();
        if (name === 'src') srcChanged(el);
        else if (name === 'kind' || name === 'default') { const m = parentMedia(el); if (m) syncTracks(m); }
      },
      // The document has been parsed: find the media elements that have tracks.
      scanDocument() {
        const d = doc();
        if (!d) return;
        for (const v of d.querySelectorAll('video, audio')) if (v.querySelector('track')) syncTracks(v);
      },
    };
    return hooks;
  },
});
