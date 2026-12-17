// testdriver-vendor.js for SlopBrowse's WPT runner: what WebDriver would do
// (Element Click, Element Send Keys, Perform Actions), done through the
// page's own path for user input (`__dispatchUi`), so the events are
// trusted and activate the page as the user's would.
(function () {
  'use strict';
  const internal = window.test_driver_internal;
  if (!internal || typeof window.__dispatchUi !== 'function') return;
  internal.in_automation = true;

  const ui = window.__dispatchUi;
  const sleep = ms => new Promise(r => setTimeout(r, Math.max(0, ms || 0)));

  // Find the <iframe> element whose contentWindow is `win` (recursively for nested frames).
  function findFrameForWindow(win, rootDoc = document) {
    if (!win || win === window) return null;
    const frames = rootDoc.querySelectorAll('iframe');
    for (let i = 0; i < frames.length; i++) {
      const f = frames[i];
      if (f.contentWindow === win) return f;
      try {
        if (f.contentDocument) {
          const nested = findFrameForWindow(win, f.contentDocument);
          if (nested) return nested;
        }
      } catch (e) {}
    }
    return null;
  }

  // Content-box origin [ox, oy] of an <iframe> in top-viewport coordinates.
  function frameContentOrigin(iframe) {
    let ox = 0, oy = 0;
    let cur = iframe;
    while (cur) {
      const r = cur.getBoundingClientRect();
      const win = (cur.ownerDocument && cur.ownerDocument.defaultView) || window;
      const cs = win.getComputedStyle(cur);
      ox += r.left + (parseFloat(cs.borderLeftWidth) || 0) + (parseFloat(cs.paddingLeft) || 0);
      oy += r.top + (parseFloat(cs.borderTopWidth) || 0) + (parseFloat(cs.paddingTop) || 0);
      const parentWin = cur.ownerDocument && cur.ownerDocument.defaultView;
      cur = parentWin && parentWin !== window ? findFrameForWindow(parentWin) : null;
    }
    return [ox, oy];
  }

  // The state of the input sources (WebDriver 17.3).
  const state = {
    x: 0, y: 0, localX: 0, localY: 0, buttons: 0, over: null, down: null, last: null, count: 0, lastTime: 0,
    keys: new Set(), touchDown: false, touchTarget: null, touchX: 0, touchY: 0,
    touchAction: { x: 15, y: 15 }, touchCanceled: false,
    focusStart: null,
    wheelTx: { target: null, lastTime: 0, parent: null, prevSib: null, nextSib: null },
  };
  const isDisabledControl = el => !!(el && el.disabled && ['button', 'input', 'select', 'textarea', 'fieldset'].includes(el.localName));
  const modifiers = () => ({
    shiftKey: state.keys.has('Shift'), ctrlKey: state.keys.has('Control'),
    altKey: state.keys.has('Alt'), metaKey: state.keys.has('Meta'),
  });
  const buttonBit = b => (b === 1 ? 4 : b === 2 ? 2 : 1 << b);

  const hitTop = (x, y) => (typeof ui.hitTest === 'function' ? ui.hitTest(x, y) : document.elementFromPoint(x, y)) || document.documentElement;
  // Hit-test (topX, topY) descending into same-origin <iframe>s, returning
  // `{ target, x, y, doc, win }` where (x, y) are in `target`'s viewport.
  function hitAt(topX, topY) {
    let el = hitTop(topX, topY);
    let lx = topX, ly = topY, doc = document, win = window;
    while (el && el.localName === 'iframe') {
      let cdoc = null, cwin = null;
      try { cdoc = el.contentDocument; cwin = el.contentWindow; } catch (e) {}
      if (!cdoc || !cwin) break;
      const [ox, oy] = frameContentOrigin(el);
      const fx = topX - ox, fy = topY - oy;
      let inner = null;
      if (typeof ui.frameHitTest === 'function') inner = ui.frameHitTest(el._id, fx, fy);
      if (!inner && typeof cdoc.elementFromPoint === 'function') inner = cdoc.elementFromPoint(fx, fy);
      el = inner || cdoc.body || cdoc.documentElement;
      lx = fx; ly = fy; doc = cdoc; win = cwin;
    }
    return { target: el, x: lx, y: ly, doc, win };
  }
  const hit = (x, y) => hitAt(x, y).target;

  // Center of `el` in top-viewport coordinates (works for elements in iframes too).
  const centerTop = el => {
    const doc = el.ownerDocument || document;
    const win = doc.defaultView || window;
    const r = el.getClientRects()[0] || el.getBoundingClientRect();
    const left = Math.max(0, r.left), right = Math.min(win.innerWidth, r.right);
    const top = Math.max(0, r.top), bottom = Math.min(win.innerHeight, r.bottom);
    let cx = (left + right) / 2, cy = (top + bottom) / 2;
    if (win !== window) {
      const f = findFrameForWindow(win);
      if (f) {
        const [ox, oy] = frameContentOrigin(f);
        cx += ox; cy += oy;
      }
    }
    return [cx, cy];
  };
  const pointerInit = (extra, source, lx, ly) => Object.assign({
    clientX: lx !== undefined ? lx : state.localX,
    clientY: ly !== undefined ? ly : state.localY,
    button: -1, buttons: state.buttons, detail: 0,
    pointerType: source && source.pointerType || 'mouse', pointerId: source && source.pointerId || 1,
  }, modifiers(), extra);
  const send = (el, type, init) => (el ? ui(el._id, type, init) : true);

  // CSS `touch-action` bitmask (Pointer Events 3 §9).
  const PAN_LEFT = 1, PAN_RIGHT = 2, PAN_UP = 4, PAN_DOWN = 8, PAN_ALL = 15;
  const REPLACED_INLINE = new Set(['img', 'video', 'canvas', 'iframe', 'embed', 'object', 'input', 'select', 'textarea', 'button', 'svg']);
  const SKIP_TABLE_DISPLAY = new Set(['table-row', 'table-row-group', 'table-header-group', 'table-footer-group', 'table-column', 'table-column-group']);
  function parseTouchActionMask(raw) {
    const s = (raw || '').trim().toLowerCase();
    if (!s || s === 'auto' || s === 'manipulation') return PAN_ALL;
    if (s === 'none') return 0;
    const tokens = s.split(/\s+/);
    let mask = 0, recognized = false;
    for (const t of tokens) {
      if (t === 'pan-x') { mask |= PAN_LEFT | PAN_RIGHT; recognized = true; }
      else if (t === 'pan-y') { mask |= PAN_UP | PAN_DOWN; recognized = true; }
      else if (t === 'pan-left') { mask |= PAN_LEFT; recognized = true; }
      else if (t === 'pan-right') { mask |= PAN_RIGHT; recognized = true; }
      else if (t === 'pan-up') { mask |= PAN_UP; recognized = true; }
      else if (t === 'pan-down') { mask |= PAN_DOWN; recognized = true; }
      else if (t === 'pinch-zoom') { recognized = true; }
      else return PAN_ALL;
    }
    return recognized ? mask : PAN_ALL;
  }
  function flatParentSameDoc(n) {
    if (!n) return null;
    if (n.assignedSlot) return n.assignedSlot;
    const p = n.parentNode;
    if (!p) return null;
    if (p.nodeType === 1) return p;
    if (p.nodeType === 11 && p.host && p.host.nodeType === 1) return p.host;
    return null;
  }
  // Effective touch-action per axis: intersect along the flat-tree ancestor chain
  // within the same document up to and including the nearest user scroll container
  // for that axis (Pointer Events 3 §9.1).
  function effectiveTouchAction(el) {
    if (!el || el.nodeType !== 1) return { x: PAN_ALL, y: PAN_ALL };
    const doc = el.ownerDocument || document;
    const win = doc.defaultView || window;
    let maskX = PAN_ALL, maskY = PAN_ALL;
    let doneX = false, doneY = false;
    for (let n = el; n && (!doneX || !doneY); n = flatParentSameDoc(n)) {
      const cs = win.getComputedStyle(n);
      const disp = cs.display || '';
      const skip = (disp === 'inline' && !REPLACED_INLINE.has(n.localName) && n.namespaceURI !== 'http://www.w3.org/2000/svg')
        || SKIP_TABLE_DISPLAY.has(disp);
      if (!skip) {
        const m = parseTouchActionMask(cs.getPropertyValue('touch-action'));
        if (!doneX) maskX &= m;
        if (!doneY) maskY &= m;
      }
      const isRoot = n === doc.documentElement;
      const scrollX = isRoot || cs.overflowX === 'auto' || cs.overflowX === 'scroll';
      const scrollY = isRoot || cs.overflowY === 'auto' || cs.overflowY === 'scroll';
      if (scrollX) doneX = true;
      if (scrollY) doneY = true;
    }
    return { x: maskX, y: maskY };
  }

  // The nearest focusable ancestor of what was pressed gets focus (walking
  // the flat tree and respecting delegatesFocus shadow hosts); with none,
  // focus goes back to the body.
  function focusFrom(el) {
    const doc = (el && el.ownerDocument) || document;
    const getShadow = n => (typeof ui.shadowRoot === 'function' ? ui.shadowRoot(n) : n && n.shadowRoot) || null;
    const getFlatParent = n => {
      if (!n) return null;
      if (typeof ui.assignedSlot === 'function') {
        const slot = ui.assignedSlot(n);
        if (slot) return slot;
      } else if (n.assignedSlot) {
        return n.assignedSlot;
      }
      const p = n.parentNode;
      if (p && p.host instanceof Element) return p.host;
      return p;
    };
    for (let n = el; n; n = getFlatParent(n)) {
      if (n.nodeType !== 1) continue;
      if (n.localName === 'slot' && n.namespaceURI === 'http://www.w3.org/1999/xhtml') continue;
      const sr = getShadow(n);
      if (sr && sr.delegatesFocus) {
        if (n.disabled) return;
        ui(n._id, 'focus', { viaPointer: true });
        if (doc.activeElement === n || sr.activeElement) return;
        continue;
      }
      if (n.isContentEditable || n.hasAttribute('tabindex') || n.tabIndex >= 0) {
        if (n.disabled) return;
        if (doc.activeElement === n) return;
        ui(n._id, 'focus', { viaPointer: true });
        if (doc.activeElement === n) return;
      }
    }
    const active = doc.activeElement;
    if (active && active !== doc.body) ui(active._id, 'blur', {});
  }

  // Scroll a target or its scrollable ancestors by (dx, dy), respecting
  // scroll chaining and CSS `overscroll-behavior` (`contain`/`none`).
  function performScroll(target, dx, dy, chain = true) {
    if (!dx && !dy) return false;
    const doc = (target && target.ownerDocument) || document;
    const win = doc.defaultView || window;
    let s = target;
    while (s && s.nodeType === 1) {
      const isRoot = s === doc.scrollingElement || s === doc.documentElement || s === doc.body;
      if (isRoot) {
        const sx = win.scrollX, sy = win.scrollY;
        win.scrollBy(dx, dy);
        return win.scrollX !== sx || win.scrollY !== sy;
      }
      const cs = win.getComputedStyle(s);
      const canX = dx !== 0 && (cs.overflowX === 'auto' || cs.overflowX === 'scroll') && s.scrollWidth > s.clientWidth;
      const canY = dy !== 0 && (cs.overflowY === 'auto' || cs.overflowY === 'scroll') && s.scrollHeight > s.clientHeight;
      const maxX = Math.max(0, s.scrollWidth - s.clientWidth);
      const maxY = Math.max(0, s.scrollHeight - s.clientHeight);
      const roomX = canX && ((dx > 0 && s.scrollLeft < maxX - 0.5) || (dx < 0 && s.scrollLeft > 0.5));
      const roomY = canY && ((dy > 0 && s.scrollTop < maxY - 0.5) || (dy < 0 && s.scrollTop > 0.5));
      if (roomX || roomY) {
        const bx = s.scrollLeft, by = s.scrollTop;
        s.scrollBy(roomX ? dx : 0, roomY ? dy : 0);
        if (s.scrollLeft !== bx || s.scrollTop !== by) return true;
      }
      if (!chain && (cs.overflowX === 'auto' || cs.overflowX === 'scroll' || cs.overflowY === 'auto' || cs.overflowY === 'scroll')) return false;
      const obx = cs.getPropertyValue('overscroll-behavior-x') || cs.overscrollBehaviorX || 'auto';
      const oby = cs.getPropertyValue('overscroll-behavior-y') || cs.overscrollBehaviorY || 'auto';
      if ((dx !== 0 && (obx === 'contain' || obx === 'none') && (cs.overflowX === 'auto' || cs.overflowX === 'scroll'))
        || (dy !== 0 && (oby === 'contain' || oby === 'none') && (cs.overflowY === 'auto' || cs.overflowY === 'scroll'))) {
        return false;
      }
      s = flatParentSameDoc(s);
    }
    const sx = win.scrollX, sy = win.scrollY;
    win.scrollBy(dx, dy);
    return win.scrollX !== sx || win.scrollY !== sy;
  }

  // The pointer came over another element: pointer out/over first, then compat
  // mouse out/over (Pointer Events 3 §11.1).
  function boundary(target, source, lx, ly) {
    const mouse = ((source && source.pointerType) || 'mouse') === 'mouse';
    const old = state.over;
    if (old && old.isConnected) {
      send(old, 'pointerout', pointerInit({ related: target ? target._id : null }, source, lx, ly));
    }
    if (target && target.isConnected) {
      send(target, 'pointerover', pointerInit({ related: old && old.isConnected ? old._id : null }, source, lx, ly));
    }
    if (mouse) {
      if (old && old.isConnected) {
        send(old, 'mouseout', pointerInit({ related: target ? target._id : null }, source, lx, ly));
      }
      if (target && target.isConnected) {
        send(target, 'mouseover', pointerInit({ related: old && old.isConnected ? old._id : null }, source, lx, ly));
      }
    }
    state.over = target && target.isConnected ? target : null;
  }

  // A layout change under a still pointer puts it over another element: it
  // gets the boundary events and no move (Pointer Events 3, boundary events
  // "as a result of ... layout changes"). Checked once a frame while a
  // hovering pointer is on the page.
  let watching = false;
  function watchLayout() {
    if (watching) return;
    watching = true;
    const tick = () => {
      const source = state.source;
      if (state.over && ((source && source.pointerType) || 'mouse') !== 'touch') {
        const h = hitAt(state.x, state.y);
        if (h.target !== state.over) {
          state.localX = h.x; state.localY = h.y;
          boundary(h.target, source, h.x, h.y);
        }
      }
      requestAnimationFrame(tick);
    };
    requestAnimationFrame(tick);
  }

  function move(x, y, source) {
    const prevX = state.x, prevY = state.y;
    state.x = x; state.y = y;
    state.wheelTx.target = null;
    const ptype = (source && source.pointerType) || 'mouse';
    const mouse = ptype === 'mouse';
    const touch = ptype === 'touch';
    // Non-hoverable touch pointer does not fire events before contact.
    if (touch && !state.touchDown) return;
    const h = hitAt(x, y);
    state.localX = h.x; state.localY = h.y;
    let target = h.target;
    const origSlot = target ? target.assignedSlot : null;
    const chain = [];
    for (let n = target; n && n.nodeType === 1; n = flatParentSameDoc(n)) chain.push(n);
    const liveTarget = () => {
      if (target && target.isConnected && target.assignedSlot === origSlot) return target;
      const rehit = hitAt(x, y);
      if (rehit.target) { state.localX = rehit.x; state.localY = rehit.y; return rehit.target; }
      for (const n of chain) if (n.isConnected) return n;
      return h.doc.documentElement;
    };
    if (touch) {
      const tTarget = state.touchTarget || target;
      const dx = prevX - x, dy = prevY - y;
      const totDx = state.touchX - x, totDy = state.touchY - y;
      const ta = state.touchAction || { x: PAN_ALL, y: PAN_ALL };
      const allowX = (totDx > 0 && (ta.x & PAN_RIGHT)) || (totDx < 0 && (ta.x & PAN_LEFT));
      const allowY = (totDy > 0 && (ta.y & PAN_DOWN)) || (totDy < 0 && (ta.y & PAN_UP));
      const panDx = allowX ? dx : 0, panDy = allowY ? dy : 0;
      if (state.touchCanceled) {
        if (panDx || panDy) performScroll(tTarget, panDx, panDy);
        return;
      }
      const distX = allowX ? Math.abs(totDx) : 0;
      const distY = allowY ? Math.abs(totDy) : 0;
      if (!state.touchstartCanceled && (distX >= 8 || distY >= 8) && (panDx || panDy)) {
        const ok = send(tTarget, 'touchmove', pointerInit({}, source, h.x, h.y));
        if (ok) {
          performScroll(tTarget, panDx, panDy);
          state.touchCanceled = true;
          state.buttons = 0;
          send(tTarget, 'pointercancel', pointerInit({ clientX: 0, clientY: 0, button: 0, buttons: 0 }, source, 0, 0));
          if (tTarget && tTarget.isConnected) {
            send(tTarget, 'pointerout', pointerInit({ button: 0, buttons: 0, related: null }, source, h.x, h.y));
          }
          state.over = null;
          state.down = null;
          return;
        }
      }
      if (target !== state.over) boundary(target, source, h.x, h.y);
      state.source = source;
      const moveTarget = liveTarget();
      send(moveTarget, 'pointermove', pointerInit({}, source, state.localX, state.localY));
      send(tTarget, 'touchmove', pointerInit({}, source, state.localX, state.localY));
      return;
    }
    if (target !== state.over) boundary(target, source, h.x, h.y);
    state.source = source;
    watchLayout();
    const moveTarget = liveTarget();
    send(moveTarget, 'pointermove', pointerInit({}, source, state.localX, state.localY));
    if (mouse) {
      const mouseTarget = liveTarget();
      send(mouseTarget, 'mousemove', pointerInit({}, source, state.localX, state.localY));
    }
  }

  function down(button, source) {
    const h = hitAt(state.x, state.y);
    state.localX = h.x; state.localY = h.y;
    const target = h.target;
    const origSlot = target ? target.assignedSlot : null;
    const ptype = (source && source.pointerType) || 'mouse';
    const touch = ptype === 'touch';
    const first = state.buttons === 0;
    state.buttons |= buttonBit(button);
    const now = Date.now();
    state.count = state.last === target && state.lastButton === button && now - state.lastTime < 500 ? state.count + 1 : 1;
    state.last = target; state.lastButton = button; state.lastTime = now;
    state.down = target;
    state.focusStart = target;
    if (touch) {
      // Effective touch-action is determined when touch begins, before pointerdown.
      state.touchAction = effectiveTouchAction(target);
      state.touchCanceled = false;
      state.touchDown = true;
      state.touchTarget = target;
      state.touchX = state.x; state.touchY = state.y;
      // Non-hoverable touch pointer fires pointerover/pointerenter with button:0, buttons:1 before pointerdown.
      send(target, 'pointerover', pointerInit({ button: 0, related: null }, source, h.x, h.y));
      state.over = target;
      const ok = send(target, first ? 'pointerdown' : 'pointermove', pointerInit({ button }, source, h.x, h.y));
      state.pointerdownCanceled = !ok;
      state.touchstartCanceled = !send(target, 'touchstart', pointerInit({}, source, h.x, h.y));
      return;
    }
    const ok = send(target, first ? 'pointerdown' : 'pointermove', pointerInit({ button }, source, h.x, h.y));
    let mdTarget = target;
    if (!target.isConnected || target.assignedSlot !== origSlot) {
      const rehit = hitAt(state.x, state.y);
      if (rehit.target) { mdTarget = rehit.target; state.localX = rehit.x; state.localY = rehit.y; }
    }
    if (ok && send(mdTarget, 'mousedown', pointerInit({ button, detail: state.count }, source, state.localX, state.localY))) focusFrom(mdTarget);
  }

  function up(button, source) {
    const ptype = (source && source.pointerType) || 'mouse';
    const touch = ptype === 'touch';
    if (touch && state.touchCanceled) {
      state.touchDown = false;
      state.touchTarget = null;
      state.touchCanceled = false;
      state.buttons = 0;
      state.down = null;
      state.over = null;
      return;
    }
    const h = hitAt(state.x, state.y);
    state.localX = h.x; state.localY = h.y;
    const target = h.target;
    const targetWin = h.win || window;
    state.buttons &= ~buttonBit(button);
    // Where the pointerup really went (a capturing element gets it), for the click below.
    let upTarget = target;
    let wasCaptured = false;
    const seeUp = e => {
      upTarget = e.composedPath()[0] || e.target;
      if (upTarget && upTarget.hasPointerCapture && upTarget.hasPointerCapture(e.pointerId)) wasCaptured = true;
    };
    if (state.buttons === 0) targetWin.addEventListener('pointerup', seeUp, { capture: true, once: true });
    send(target, state.buttons === 0 ? 'pointerup' : 'pointermove', pointerInit({ button }, source, h.x, h.y));
    targetWin.removeEventListener('pointerup', seeUp, { capture: true });
    if (!(upTarget instanceof Element) || !upTarget.isConnected) upTarget = target;
    if (touch) {
      const tTarget = state.touchTarget || target;
      const tapped = Math.abs(state.x - state.touchX) < 10 && Math.abs(state.y - state.touchY) < 10;
      state.touchDown = false;
      state.touchTarget = null;
      const ok = send(tTarget, 'touchend', pointerInit({}, source, h.x, h.y));
      // A pointer that cannot hover leaves once it is lifted (Pointer Events
      // §4.1.3.2: pointerout, then pointerleave, with button: 0, buttons: 0).
      if (target && target.isConnected) send(target, 'pointerout', pointerInit({ button: 0, related: null }, source, h.x, h.y));
      state.over = null;
      const from = state.down;
      state.down = null;
      // A tap: the compatibility mouse events unless pointerdown, touchstart
      // or touchend was cancelled (Pointer Events §11.1, Touch Events §8),
      // and the click unless touchstart or touchend was. The click goes
      // where the pointerup went, so to a capturing element.
      if (!tapped || !from || state.touchstartCanceled) return;
      if (ok && !state.pointerdownCanceled) {
        send(target, 'mousemove', pointerInit({}, source, h.x, h.y));
        if (send(target, 'mousedown', pointerInit({ button: 0, buttons: 1, detail: state.count }, source, h.x, h.y))) focusFrom(target);
        send(target, 'mouseup', pointerInit({ button: 0, buttons: 0, detail: state.count }, source, h.x, h.y));
      }
      if (!ok) return;
      let common = upTarget;
      if (!wasCaptured) while (common && !common.contains(from)) common = common.parentNode;
      if (common && common.nodeType === 1) send(common, 'click', pointerInit({ button: 0, buttons: 0, detail: state.count, activate: true }, source, h.x, h.y));
      return;
    }
    send(target, 'mouseup', pointerInit({ button, detail: state.count }, source, h.x, h.y));
    const from = state.down;
    state.down = null;
    if (!from) return;
    // click (or auxclick) goes to the capturing element if captured, else the
    // common ancestor of press and release (Pointer Events 3 §4.2.4).
    let common = upTarget;
    if (!wasCaptured) while (common && !common.contains(from)) common = common.parentNode;
    if (!common || common.nodeType !== 1) return;
    if (button === 0) {
      if (common.localName === 'iframe' && typeof ui.frameLive === 'function' && ui.frameLive(common._id)) {
        const [ox, oy] = frameContentOrigin(common);
        if (typeof ui.frameClick === 'function') ui.frameClick(common._id, Math.max(1, state.x - ox), Math.max(1, state.y - oy));
        return;
      }
      send(common, 'click', pointerInit({ button, detail: state.count, activate: true }, source, h.x, h.y));
      if (state.count === 2) send(common, 'dblclick', pointerInit({ button, detail: 2 }, source, h.x, h.y));
    } else {
      send(common, 'auxclick', pointerInit({ button, detail: state.count }, source, h.x, h.y));
      if (button === 2) send(common, 'contextmenu', pointerInit({ button, detail: 0 }, source, h.x, h.y));
    }
  }

  // Keys: the WebDriver code points for the special ones.
  const SPECIAL = {
    '': 'Unidentified', '': 'Cancel', '': 'Help', '': 'Backspace', '': 'Tab', '': 'Clear',
    '': 'Enter', '': 'Enter', '': 'Shift', '': 'Control', '': 'Alt', '': 'Pause',
    '': 'Escape', '': ' ', '': 'PageUp', '': 'PageDown', '': 'End', '': 'Home',
    '': 'ArrowLeft', '': 'ArrowUp', '': 'ArrowRight', '': 'ArrowDown', '': 'Insert', '': 'Delete',
    '': ';', '': '=', '': '*', '': '+', '': ',', '': '-', '': '.', '': '/',
    '': 'Meta', '': 'ZenkakuHankaku', '': 'Shift', '': 'Control', '': 'Alt', '': 'Meta',
    '': 'PageUp', '': 'PageDown', '': 'End', '': 'Home', '': 'ArrowLeft', '': 'ArrowUp',
    '': 'ArrowRight', '': 'ArrowDown', '': 'Insert', '': 'Delete',
  };
  for (let i = 0; i < 10; i++) SPECIAL[String.fromCharCode(0xE01A + i)] = String(i);
  for (let i = 0; i < 12; i++) SPECIAL[String.fromCharCode(0xE031 + i)] = 'F' + (i + 1);
  const CODES = {
    Backspace: 8, Tab: 9, Enter: 13, Shift: 16, Control: 17, Alt: 18, Pause: 19, Escape: 27, ' ': 32, PageUp: 33, PageDown: 34,
    End: 35, Home: 36, ArrowLeft: 37, ArrowUp: 38, ArrowRight: 39, ArrowDown: 40, Insert: 45, Delete: 46, Meta: 91,
    ';': 186, '=': 187, ',': 188, '-': 189, '.': 190, '/': 191, '`': 192, '[': 219, '\\': 220, ']': 221, "'": 222,
  };
  const PUNCT = { ';': 'Semicolon', '=': 'Equal', ',': 'Comma', '-': 'Minus', '.': 'Period', '/': 'Slash', '`': 'Backquote',
    '[': 'BracketLeft', '\\': 'Backslash', ']': 'BracketRight', "'": 'Quote', ' ': 'Space' };
  function describe(raw) {
    const key = SPECIAL[raw] || raw;
    const right = raw >= '' && raw <= '';
    const numpad = raw >= '' && raw <= '';
    let code = '', keyCode = 0;
    if (/^[a-z]$/i.test(key)) { code = 'Key' + key.toUpperCase(); keyCode = key.toUpperCase().charCodeAt(0); }
    else if (/^[0-9]$/.test(key)) { code = (numpad ? 'Numpad' : 'Digit') + key; keyCode = numpad ? 96 + Number(key) : key.charCodeAt(0); }
    else if (/^F\d+$/.test(key)) { code = key; keyCode = 111 + Number(key.slice(1)); }
    else if (key === 'Shift' || key === 'Control' || key === 'Alt' || key === 'Meta') { code = (key === 'Control' ? 'Control' : key) + (right ? 'Right' : 'Left'); keyCode = CODES[key]; }
    else { code = PUNCT[key] || (key.length > 1 ? key : ''); keyCode = CODES[key] || 0; }
    return { key, code, keyCode, printable: [...key].length === 1 };
  }

  // Input events the user's typing causes are trusted.
  const inputEvent = (type, init) => { return window.__trustEvent(new InputEvent(type, init)); };
  const editable = el => el && (el.localName === 'textarea'
    || (el.localName === 'input' && !['checkbox', 'radio', 'button', 'submit', 'reset', 'image', 'file', 'hidden', 'range', 'color'].includes(el.type)));

  // What a key does once nothing cancelled its keydown.
  function keyAction(d, ctx) {
    const doc = (ctx && ctx.document) || document;
    const win = (ctx && ctx.document && ctx) || window;
    const el = doc.activeElement;
    const mods = modifiers();
    if (d.key === 'Tab') return tabFrom(el, mods.shiftKey);
    if (d.key === 'Enter' && el && el.localName === 'input' && el.form) {
      if (typeof el.form.requestSubmit === 'function') el.form.requestSubmit(); else el.form.submit();
      return;
    }
    if ((d.key === ' ' || d.key === 'Enter') && el && (el.localName === 'button' || (el.localName === 'input' && ['checkbox', 'radio', 'button', 'submit', 'reset'].includes(el.type)) || (d.key === 'Enter' && el.localName === 'a'))) {
      el.click();
      return;
    }
    if (mods.ctrlKey || mods.altKey || mods.metaKey) return;
    if (editable(el)) {
      const value = el.value;
      let start = value.length, end = value.length;
      try { if (el.selectionStart != null) { start = el.selectionStart; end = el.selectionEnd; } } catch (e) {}
      let text = null, next = value, caret = start, inputType;
      if (d.printable) { text = d.key; next = value.slice(0, start) + text + value.slice(end); caret = start + text.length; inputType = 'insertText'; }
      else if (d.key === 'Backspace') { const s = start === end ? Math.max(0, start - 1) : start; next = value.slice(0, s) + value.slice(end); caret = s; inputType = 'deleteContentBackward'; }
      else if (d.key === 'Delete') { const e = start === end ? Math.min(value.length, end + 1) : end; next = value.slice(0, start) + value.slice(e); inputType = 'deleteContentForward'; }
      else if (d.key === 'Enter' && el.localName === 'textarea') { text = '\n'; next = value.slice(0, start) + '\n' + value.slice(end); caret = start + 1; inputType = 'insertLineBreak'; }
      else return;
      if (el.readOnly || el.disabled) return;
      const before = inputEvent('beforeinput', { bubbles: true, cancelable: true, composed: true, inputType, data: text });
      if (!el.dispatchEvent(before)) return;
      if (text !== null) {
        const te = doc.createEvent('TextEvent');
        te.initTextEvent('textInput', true, true, win, text);
        window.__trustEvent(te);
        if (!el.dispatchEvent(te)) return;
      }
      const prevStart = start, prevEnd = end;
      el.value = next;
      el._userDirty = true;
      try {
        el.setSelectionRange(caret, caret);
        if ((caret !== prevStart || caret !== prevEnd) && caret === next.length) {
          setTimeout(() => {
            const se = new Event('selectionchange', { bubbles: true, composed: true });
            window.__trustEvent(se);
            el.dispatchEvent(se);
          }, 0);
        }
      } catch (e) {}
      el.dispatchEvent(inputEvent('input', { bubbles: true, composed: true, inputType, data: text }));
      return;
    }
    // (In an editing host the page's own key handling edits: prelude.js.)
    if (el && el.isContentEditable) return;
    // Keyboard scrolling for focused scrollable containers or viewport.
    if (!editable(el) && !(el && el.isContentEditable)) {
      const scroller = el && el.nodeType === 1 ? el : doc.scrollingElement || doc.documentElement;
      const pageStep = (scroller && scroller.clientHeight > 0 ? scroller.clientHeight : win.innerHeight) * 0.875;
      const step = 40;
      let dx = 0, dy = 0;
      if (d.key === 'PageDown') dy = pageStep;
      else if (d.key === 'PageUp') dy = -pageStep;
      else if (d.key === 'ArrowDown') dy = step;
      else if (d.key === 'ArrowUp') dy = -step;
      else if (d.key === 'ArrowRight') dx = step;
      else if (d.key === 'ArrowLeft') dx = -step;
      else if (d.key === 'End') dy = 1e7;
      else if (d.key === 'Home') dy = -1e7;
      if (dx || dy) performScroll(scroller, dx, dy, false);
    }
  }

  // Sequential focus navigation over the document's flat tree per HTML §6.6.3:
  // recursive per-scope ordering (Document, ShadowRoot, <slot>), positive
  // tabindex first within each scope, delegatesFocus, negative tabindex scope
  // exclusion, and popover focus navigation order.
  function tabFrom(el, back) {
    const getShadow = n => (typeof ui.shadowRoot === 'function' ? ui.shadowRoot(n) : n && n.shadowRoot) || null;
    while (el) {
      const sr = getShadow(el);
      if (sr && sr.activeElement) el = sr.activeElement;
      else break;
    }
    // HTML §6.12.4: open popovers with a connected external invoker appear
    // in focus order immediately after their invoker instead of their DOM position.
    const byInvoker = new Map();
    const invokedPopovers = new Set();
    const getTrigger = typeof ui.popoverTrigger === 'function' ? ui.popoverTrigger : null;
    if (getTrigger) {
      const scanPopovers = root => {
        for (let n = root.firstElementChild; n; n = n.nextElementSibling) {
          if (n.hasAttribute('popover') && n.matches(':popover-open')) {
            const trig = getTrigger(n);
            if (trig && trig.isConnected && !n.contains(trig)) {
              invokedPopovers.add(n);
              let list = byInvoker.get(trig);
              if (!list) byInvoker.set(trig, list = []);
              list.push(n);
            }
          }
          const sr = getShadow(n);
          if (sr) scanPopovers(sr);
          scanPopovers(n);
        }
      };
      scanPopovers(document);
    }
    const isSlotInShadow = n => n.localName === 'slot' && n.namespaceURI === 'http://www.w3.org/1999/xhtml' && n.getRootNode() instanceof ShadowRoot;
    const isHiddenSubtree = n =>
      (n.hidden === 'until-found' || n.hidden === true) ||
      (n.hasAttribute('popover') && !n.matches(':popover-open')) ||
      (n.localName === 'dialog' && !n.hasAttribute('open') && !n.matches(':popover-open')) ||
      n.inert === true ||
      (n.hasAttribute && n.hasAttribute('inert'));
    const parseTabIndexAttr = n => {
      if (!n || !n.hasAttribute || !n.hasAttribute('tabindex')) return null;
      const m = /^[\t\n\f\r ]*([+-]?\d+)/.exec(n.getAttribute('tabindex'));
      return m ? parseInt(m[1], 10) : null;
    };
    const scopeOwnerTabIndex = n => {
      const v = parseTabIndexAttr(n);
      if (v !== null) return v;
      return n.tabIndex > 0 ? n.tabIndex : 0;
    };
    const isSeqFocusable = n => {
      if (n.localName === 'slot' && n.namespaceURI === 'http://www.w3.org/1999/xhtml') return false;
      const sr = getShadow(n);
      if (sr && sr.delegatesFocus) return false;
      return n.tabIndex >= 0 && !n.disabled && n.getClientRects().length > 0;
    };

    // Build flat-tree preorder index for cross-shadow-boundary ordering, and
    // track any excluded negative-tabindex scope that contains `el`.
    const flatIndex = new Map();
    let flatSeq = 0;
    const indexFlat = root => {
      for (let n = root.firstElementChild; n; n = n.nextElementSibling) indexFlatNode(n);
    };
    const indexFlatNode = n => {
      if (!n || n.nodeType !== 1 || flatIndex.has(n)) return;
      flatIndex.set(n, flatSeq++);
      if (isSlotInShadow(n)) {
        const assigned = n.assignedNodes();
        if (assigned.length > 0) {
          for (let i = 0; i < assigned.length; i++) {
            if (assigned[i].nodeType === 1) indexFlatNode(assigned[i]);
          }
          return;
        }
        indexFlat(n);
        return;
      }
      const sr = getShadow(n);
      if (sr) {
        indexFlat(sr);
        return;
      }
      indexFlat(n);
    };
    indexFlat(document);

    const visitedPopovers = new Set();
    const sortScopeItems = items => {
      const pos = items.filter(it => it.tabIndex > 0).sort((a, b) => (a.tabIndex - b.tabIndex) || (a.order - b.order));
      const zero = items.filter(it => it.tabIndex === 0);
      const out = [];
      for (let i = 0; i < pos.length; i++) out.push(...pos[i].nodes);
      for (let i = 0; i < zero.length; i++) out.push(...zero[i].nodes);
      return out;
    };
    const collectIntoScope = (n, items, seqRef, allowInvoked) => {
      if (!n || n.nodeType !== 1) return;
      if (isHiddenSubtree(n)) return;
      if (!allowInvoked && invokedPopovers.has(n)) return;
      if (invokedPopovers.has(n)) {
        if (visitedPopovers.has(n)) return;
        visitedPopovers.add(n);
      }
      if (isSlotInShadow(n)) {
        const ownerTi = scopeOwnerTabIndex(n);
        if (ownerTi >= 0) {
          const assigned = n.assignedNodes();
          const sub = assigned.length > 0
            ? buildScopeFromList(assigned.filter(x => x.nodeType === 1))
            : buildScopeFromContainer(n);
          if (sub.length) items.push({ tabIndex: ownerTi, order: seqRef.v++, nodes: sub });
        }
      } else {
        const sr = getShadow(n);
        if (sr) {
          const ownerTi = scopeOwnerTabIndex(n);
          if (ownerTi >= 0) {
            const sub = buildScopeFromContainer(sr);
            const combined = isSeqFocusable(n) ? [n, ...sub] : sub;
            if (combined.length) items.push({ tabIndex: ownerTi, order: seqRef.v++, nodes: combined });
          }
        } else {
          if (isSeqFocusable(n)) {
            items.push({ tabIndex: n.tabIndex, order: seqRef.v++, nodes: [n] });
          }
          for (let c = n.firstElementChild; c; c = c.nextElementSibling) {
            collectIntoScope(c, items, seqRef, false);
          }
        }
      }
      const popped = byInvoker.get(n);
      if (popped) {
        for (const p of popped) collectIntoScope(p, items, seqRef, true);
      }
    };
    const buildScopeFromContainer = container => {
      const items = [];
      const seqRef = { v: 0 };
      for (let c = container.firstElementChild; c; c = c.nextElementSibling) {
        collectIntoScope(c, items, seqRef, false);
      }
      return sortScopeItems(items);
    };
    const buildScopeFromList = list => {
      const items = [];
      const seqRef = { v: 0 };
      for (let i = 0; i < list.length; i++) {
        collectIntoScope(list[i], items, seqRef, false);
      }
      return sortScopeItems(items);
    };

    let order = buildScopeFromContainer(document);
    if (typeof ui.focusgroupFilterOrder === 'function') {
      order = ui.focusgroupFilterOrder(order, el);
    }
    const focusStart = state.focusStart && state.focusStart.isConnected ? state.focusStart : null;
    const at = order.indexOf(el);
    let next = null;
    if (at >= 0) {
      next = order[(at + (back ? -1 : 1) + order.length) % order.length];
    } else {
      // If `el` is inside an excluded scope (a shadow host or <slot> with
      // explicit negative tabindex), navigate within that scope first before
      // exiting to the enclosing focus order in flat-tree order.
      let anchor = el;
      if (el && el.nodeType === 1 && el.isConnected) {
        const getFlatParent = n => {
          if (!n) return null;
          if (typeof ui.assignedSlot === 'function') {
            const s = ui.assignedSlot(n);
            if (s) return s;
          } else if (n.assignedSlot) {
            return n.assignedSlot;
          }
          const p = n.parentNode;
          if (p && p.host instanceof Element) return p.host;
          return p;
        };
        let excludedOwner = null;
        for (let p = getFlatParent(el); p; p = getFlatParent(p)) {
          if (p.nodeType === 1 && (getShadow(p) || isSlotInShadow(p)) && scopeOwnerTabIndex(p) < 0) {
            excludedOwner = p;
            break;
          }
        }
        if (excludedOwner) {
          const subOrder = isSlotInShadow(excludedOwner)
            ? (excludedOwner.assignedNodes().length > 0
              ? buildScopeFromList(excludedOwner.assignedNodes().filter(x => x.nodeType === 1))
              : buildScopeFromContainer(excludedOwner))
            : buildScopeFromContainer(getShadow(excludedOwner));
          const subIdx = subOrder.indexOf(el);
          if (subIdx >= 0) {
            const candIdx = subIdx + (back ? -1 : 1);
            if (candIdx >= 0 && candIdx < subOrder.length) {
              next = subOrder[candIdx];
            } else {
              anchor = excludedOwner;
            }
          } else {
            anchor = excludedOwner;
          }
        }
      }
      if (!next) {
        if (!order.length) return;
        const refNode = (focusStart && flatIndex.has(focusStart))
          ? focusStart
          : (anchor && anchor.nodeType === 1 && anchor !== document.body && anchor !== document.documentElement && anchor.isConnected && flatIndex.has(anchor) ? anchor : null);
        if (refNode) {
          const refPos = flatIndex.get(refNode);
          const afterIdx = order.findIndex(n => (flatIndex.get(n) ?? -1) > refPos);
          if (!back) {
            next = afterIdx >= 0 ? order[afterIdx] : order[0];
          } else {
            const beforeIdx = afterIdx >= 0 ? afterIdx - 1 : order.length - 1;
            next = beforeIdx >= 0 ? order[beforeIdx] : order[order.length - 1];
          }
        } else {
          next = back ? order[order.length - 1] : order[0];
        }
      }
    }
    if (!next) return;
    state.focusStart = null;
    ui(next._id, 'focus', { viaPointer: false });
  }

  function keyTargetId(ctx) {
    if (!ctx || ctx === window) return null;
    try {
      const doc = ctx.document;
      const el = (doc && (doc.activeElement || doc.body || doc.documentElement)) || null;
      return el ? el._id : null;
    } catch (e) { return null; }
  }
  function keyDown(raw, ctx) {
    const d = describe(raw);
    const repeat = state.keys.has(d.key);
    if (['Shift', 'Control', 'Alt', 'Meta'].includes(d.key)) state.keys.add(d.key);
    const init = Object.assign({ key: d.key, code: d.code, keyCode: d.keyCode, repeat }, modifiers());
    const tid = keyTargetId(ctx);
    if (!ui(tid, 'keydown', init)) return;
    if (d.printable && !state.keys.has('Control') && !state.keys.has('Meta')) {
      if (!ui(tid, 'keypress', Object.assign({}, init, { keyCode: d.key.charCodeAt(0) }))) return;
    } else if (d.key === 'Enter') {
      if (!ui(tid, 'keypress', Object.assign({}, init, { keyCode: 13 }))) return;
    }
    keyAction(d, ctx);
  }
  function keyUp(raw, ctx) {
    const d = describe(raw);
    state.keys.delete(d.key);
    ui(keyTargetId(ctx), 'keyup', Object.assign({ key: d.key, code: d.code, keyCode: d.keyCode }, modifiers()));
  }

  internal.click = async function (element, coords) {
    await Promise.resolve();
    let x = coords.x, y = coords.y;
    if (element && element.ownerDocument && element.ownerDocument !== document) {
      const f = findFrameForWindow(element.ownerDocument.defaultView);
      if (f) { const [ox, oy] = frameContentOrigin(f); x += ox; y += oy; }
    }
    if (element && element.localName === 'iframe' && typeof ui.frameLive === 'function' && ui.frameLive(element._id)) {
      const [ox, oy] = frameContentOrigin(element);
      if (typeof ui.frameClick === 'function') ui.frameClick(element._id, Math.max(1, x - ox), Math.max(1, y - oy));
      await sleep(20);
      return;
    }
    move(x, y);
    down(0);
    up(0);
    await sleep(0);
  };

  internal.send_keys = async function (element, keys) {
    const doc = (element && element.ownerDocument) || document;
    const ctx = doc.defaultView || window;
    if (doc.activeElement !== element && element !== doc.body) {
      if (element === doc.documentElement) {
        const cur = doc.activeElement;
        if (cur && cur !== doc.body && cur !== doc.documentElement) ui(cur._id, 'blur', {});
      } else {
        ui(element._id, 'focus', { viaPointer: false });
      }
      if (editable(element)) { try { const n = element.value.length; element.setSelectionRange(n, n); } catch (e) {} }
      // WebDriver Element Send Keys: in an element that is content editable
      // and not focused, after its content (drivers keep a selection that is
      // already in it).
      else if (element.isContentEditable) {
        try {
          const s = ctx.getSelection(), r = s.rangeCount ? s.getRangeAt(0) : null;
          if (!r || !element.contains(r.startContainer)) s.collapse(element, element.childNodes.length);
        } catch (e) {}
      }
    }
    for (const ch of keys) {
      keyDown(ch, ctx);
      if (!['Shift', 'Control', 'Alt', 'Meta'].includes(describe(ch).key)) keyUp(ch, ctx);
    }
    for (const k of [...state.keys]) keyUp({ Shift: '', Control: '', Alt: '', Meta: '' }[k], ctx);
    await sleep(0);
  };

  internal.action_sequence = async function (sources, context) {
    const ctx = (context && context !== window) ? context : null;
    const ctxFrame = ctx ? findFrameForWindow(ctx) : null;
    const ctxOffset = ctxFrame ? frameContentOrigin(ctxFrame) : [0, 0];
    await Promise.resolve();
    state.wheelTx.target = null;
    const ticks = Math.max(0, ...sources.map(s => s.actions.length));
    for (let i = 0; i < ticks; i++) {
      let wait = 0;
      for (const source of sources) {
        const a = source.actions[i];
        if (!a) continue;
        const pointer = Object.assign({ pointerId: 1 }, source.parameters || {}, { pointerType: source.parameters && source.parameters.pointerType || 'mouse' });
        if (a.duration) wait = Math.max(wait, a.duration);
        switch (a.type) {
          case 'pause': break;
          case 'keyDown': keyDown(a.value, ctx); break;
          case 'keyUp': keyUp(a.value, ctx); break;
          case 'pointerMove': {
            let x = a.x || 0, y = a.y || 0;
            if (a.origin === 'pointer') { x += state.x; y += state.y; }
            else if (a.origin && a.origin !== 'viewport' && a.origin.nodeType === 1) { const c = centerTop(a.origin); x = Math.floor(x + c[0]); y = Math.floor(y + c[1]); }
            else { x += ctxOffset[0]; y += ctxOffset[1]; }
            if (x < 0 || y < 0 || x >= window.innerWidth || y >= window.innerHeight) throw new Error('move target out of bounds');
            move(x, y, pointer);
            break;
          }
          case 'pointerDown': down(a.button || 0, pointer); break;
          case 'pointerUp': up(a.button || 0, pointer); break;
          case 'pointerCancel': {
            const cTarget = state.touchTarget || state.down || state.over;
            state.buttons = 0; state.down = null; state.touchDown = false; state.touchCanceled = false;
            if (cTarget && cTarget.isConnected) {
              send(cTarget, 'pointercancel', pointerInit({ clientX: 0, clientY: 0, button: 0, buttons: 0 }, pointer, 0, 0));
              send(cTarget, 'pointerout', pointerInit({ button: 0, buttons: 0, related: null }, pointer));
            }
            state.over = null;
            break;
          }
          case 'scroll': {
            let x = a.x || 0, y = a.y || 0;
            if (a.origin && a.origin !== 'viewport' && a.origin.nodeType === 1) { const c = centerTop(a.origin); x = Math.floor(x + c[0]); y = Math.floor(y + c[1]); }
            else { x += ctxOffset[0]; y += ctxOffset[1]; }
            const now = Date.now();
            let target = state.wheelTx.target;
            let lx = x, ly = y;
            if (target && (!target.isConnected || now - state.wheelTx.lastTime > 1500
              || target.parentNode !== state.wheelTx.parent
              || target.previousSibling !== state.wheelTx.prevSib
              || target.nextSibling !== state.wheelTx.nextSib)) target = null;
            if (target) {
              const tw = (target.ownerDocument && target.ownerDocument.defaultView) || window;
              const d = tw.getComputedStyle(target).display;
              if (d === 'none' || d === 'contents' || target.getClientRects().length === 0) target = null;
            }
            if (!target) {
              const h = hitAt(x, y);
              target = h.target; lx = h.x; ly = h.y;
              state.wheelTx.target = target;
              state.wheelTx.parent = target ? target.parentNode : null;
              state.wheelTx.prevSib = target ? target.previousSibling : null;
              state.wheelTx.nextSib = target ? target.nextSibling : null;
            }
            state.wheelTx.lastTime = now;
            const dx = a.deltaX || 0, dy = a.deltaY || 0;
            const wInit = Object.assign({ clientX: lx, clientY: ly, deltaX: dx, deltaY: dy, buttons: state.buttons }, modifiers());
            const wheelOk = ui(target._id, 'wheel', wInit);
            const mwOk = wheelOk ? ui(target._id, 'mousewheel', wInit) : false;
            if (wheelOk && mwOk) performScroll(target, dx, dy);
            break;
          }
        }
      }
      await sleep(wait);
    }
  };

  internal.freeze = async function () {};
  internal.minimize_window = async function () { return { x: 0, y: 0, width: window.outerWidth, height: window.outerHeight }; };
  internal.get_window_rect = async function () { return { x: 0, y: 0, width: window.outerWidth, height: window.outerHeight }; };

  // =========================================================================
  // Accessibility: Get Computed Role & Get Computed Label
  // (HTML-AAM, SVG-AAM, WAI-ARIA 1.2/1.3, Core-AAM, AccName 1.2)
  // =========================================================================

  const CONCRETE_ARIA_ROLES = new Set([
    'alert', 'alertdialog', 'application', 'article', 'banner', 'blockquote',
    'button', 'caption', 'cell', 'checkbox', 'code', 'columnheader', 'combobox',
    'complementary', 'contentinfo', 'definition', 'deletion', 'dialog',
    'directory', 'document', 'emphasis', 'feed', 'figure', 'form', 'generic',
    'grid', 'gridcell', 'group', 'heading', 'image', 'img', 'insertion', 'link',
    'list', 'listbox', 'listitem', 'log', 'main', 'mark', 'marquee', 'math',
    'menu', 'menubar', 'menuitem', 'menuitemcheckbox', 'menuitemradio', 'meter',
    'navigation', 'none', 'note', 'option', 'paragraph', 'presentation',
    'progressbar', 'radio', 'radiogroup', 'region', 'row', 'rowgroup',
    'rowheader', 'scrollbar', 'search', 'searchbox', 'separator', 'slider',
    'spinbutton', 'status', 'strong', 'subscript', 'suggestion', 'superscript',
    'switch', 'tab', 'table', 'tablist', 'tabpanel', 'term', 'textbox', 'time',
    'timer', 'toolbar', 'tooltip', 'tree', 'treegrid', 'treeitem',
    'graphics-document', 'graphics-object', 'graphics-symbol',
  ]);

  const GLOBAL_ARIA_ATTRS = [
    'aria-atomic', 'aria-braillelabel', 'aria-brailleroledescription',
    'aria-busy', 'aria-controls', 'aria-current', 'aria-describedby',
    'aria-description', 'aria-details', 'aria-disabled', 'aria-dropeffect',
    'aria-errormessage', 'aria-flowto', 'aria-grabbed', 'aria-haspopup',
    'aria-hidden', 'aria-invalid', 'aria-keyshortcuts', 'aria-label',
    'aria-labelledby', 'aria-live', 'aria-owns', 'aria-relevant',
    'aria-roledescription',
  ];

  const NAME_FROM_CONTENT_ROLES = new Set([
    'button', 'cell', 'checkbox', 'columnheader', 'gridcell', 'heading',
    'link', 'menuitem', 'menuitemcheckbox', 'menuitemradio', 'option',
    'radio', 'row', 'rowheader', 'switch', 'tab', 'tooltip', 'treeitem',
  ]);

  const NAME_PROHIBITED_ROLES = new Set([
    'caption', 'code', 'deletion', 'emphasis', 'generic', 'insertion',
    'mark', 'none', 'paragraph', 'presentation', 'strong', 'subscript',
    'superscript', 'suggestion', 'term', 'time',
  ]);

  const SVG_NS = 'http://www.w3.org/2000/svg';
  const XLINK_NS = 'http://www.w3.org/1999/xlink';

  const trimAsciiWs = s => (s || '').replace(/^[\t\n\f\r ]+|[\t\n\f\r ]+$/g, '');
  const collapseAsciiWs = s => (s || '').replace(/[\t\n\f\r ]+/g, ' ');
  const normalizeAccText = s => trimAsciiWs(collapseAsciiWs(s));

  function hasGlobalAriaAttr(el) {
    for (let i = 0; i < GLOBAL_ARIA_ATTRS.length; i++) {
      const a = GLOBAL_ARIA_ATTRS[i];
      if (el.hasAttribute(a)) {
        const v = el.getAttribute(a);
        if (a === 'aria-label' || a === 'aria-labelledby') {
          if (trimAsciiWs(v) !== '') return true;
        } else {
          return true;
        }
      }
    }
    return false;
  }

  function isNativelyFocusable(el) {
    const tag = el.localName;
    if (el.disabled) return false;
    if ((tag === 'a' || tag === 'area') && (el.hasAttribute('href') || (el.namespaceURI === SVG_NS && (el.hasAttributeNS(XLINK_NS, 'href') || el.hasAttribute('xlink:href'))))) return true;
    if (tag === 'button' || tag === 'select' || tag === 'textarea') return true;
    if (tag === 'input' && (el.getAttribute('type') || 'text').toLowerCase() !== 'hidden') return true;
    if (tag === 'summary' && el.parentElement && el.parentElement.localName === 'details') {
      let first = el.parentElement.firstElementChild;
      while (first && first.localName !== 'summary') first = first.nextElementSibling;
      if (first === el) return true;
    }
    if (el.isContentEditable) return true;
    return false;
  }

  function isFocusableForAria(el) {
    if (el.hasAttribute('tabindex')) {
      const n = parseInt(el.getAttribute('tabindex'), 10);
      if (!Number.isNaN(n)) return true;
    }
    return isNativelyFocusable(el);
  }

  function parentElementFlat(node) {
    if (!node) return null;
    if (node.assignedSlot) return node.assignedSlot;
    const p = node.parentNode;
    if (!p) return null;
    if (p.nodeType === 1) return p;
    if (p.nodeType === 11 && p.host && p.host.nodeType === 1) return p.host;
    return null;
  }

  function isRenderedHidden(el) {
    if (!el || el.nodeType !== 1) return false;
    const tag = el.localName;
    if (tag === 'script' || tag === 'style' || tag === 'template' || tag === 'head' || tag === 'noscript' || tag === 'title') {
      if (!(el.namespaceURI === SVG_NS && tag === 'title')) return true;
    }
    if (el.hasAttribute('hidden')) return true;
    try {
      const cs = getComputedStyle(el);
      if (cs.display === 'none') return true;
      if (cs.visibility === 'hidden' || cs.visibility === 'collapse') return true;
    } catch (e) {}
    return false;
  }

  function isAriaHidden(el) {
    if (!el || el.nodeType !== 1) return false;
    return (el.getAttribute('aria-hidden') || '').toLowerCase() === 'true';
  }

  function isSelfOrAncestorDisplayNone(el) {
    for (let n = el; n; n = parentElementFlat(n)) {
      if (n.hasAttribute('hidden')) return true;
      try {
        if (getComputedStyle(n).display === 'none') return true;
      } catch (e) {}
    }
    return false;
  }

  function isElementHiddenForAccName(el) {
    if (!el || el.nodeType !== 1) return false;
    const tag = el.localName;
    if (tag === 'script' || tag === 'style' || tag === 'template' || tag === 'head' || tag === 'noscript') return true;
    if (tag === 'title' && el.namespaceURI !== SVG_NS) return true;
    if (isAriaHidden(el)) return true;
    if (el.hasAttribute('hidden')) return true;
    try {
      const cs = getComputedStyle(el);
      if (cs.display === 'none' || cs.visibility === 'hidden' || cs.visibility === 'collapse') return true;
    } catch (e) {}
    return false;
  }

  function resolveIdInRoot(el, id) {
    if (!id) return null;
    try {
      const root = el.getRootNode ? el.getRootNode() : document;
      if (root && typeof root.getElementById === 'function') {
        const found = root.getElementById(id);
        if (found) return found;
      }
    } catch (e) {}
    return document.getElementById(id);
  }

  function hasAuthorName(el, includeTitle) {
    if (el.hasAttribute('aria-labelledby')) {
      const ids = trimAsciiWs(el.getAttribute('aria-labelledby')).split(/[\t\n\f\r ]+/).filter(Boolean);
      for (const id of ids) {
        const target = resolveIdInRoot(el, id);
        if (target) {
          const text = computeAccName(target, {
            inLabelledBy: true,
            forceHidden: isElementHiddenForAccName(target),
            isRecursive: true,
            visited: new Set([el]),
            referenced: new Set(),
            root: target,
            skipElement: null,
          });
          if (normalizeAccText(text) !== '') return true;
        }
      }
    }
    if (el.hasAttribute('aria-label') && trimAsciiWs(el.getAttribute('aria-label')) !== '') return true;
    if (includeTitle && el.hasAttribute('title') && trimAsciiWs(el.getAttribute('title')) !== '') return true;
    return false;
  }

  function normalizeRoleSynonym(role) {
    if (role === 'img') return 'image';
    if (role === 'directory') return 'list';
    if (role === 'presentation') return 'none';
    return role;
  }

  function hasValidDatalist(el) {
    const id = el.getAttribute('list');
    if (!id) return false;
    const target = resolveIdInRoot(el, id);
    return !!(target && target.localName === 'datalist');
  }

  function closestTable(el) {
    let p = parentElementFlat(el);
    while (p) {
      if (p.localName === 'table') return p;
      const r = getRawExplicitRole(p);
      if (r === 'table' || r === 'grid' || r === 'treegrid') return p;
      if (p.localName === 'tbody' || p.localName === 'thead' || p.localName === 'tfoot' || p.localName === 'tr') {
        p = parentElementFlat(p);
        continue;
      }
      // display: contents wrappers
      try {
        if (getComputedStyle(p).display === 'contents') {
          p = parentElementFlat(p);
          continue;
        }
      } catch (e) {}
      break;
    }
    return null;
  }

  function getRawExplicitRole(el) {
    if (!el || !el.hasAttribute('role')) return null;
    const tokens = el.getAttribute('role').split(/[\t\n\f\r ]+/).filter(Boolean);
    for (const raw of tokens) {
      const r = raw.toLowerCase();
      if (!CONCRETE_ARIA_ROLES.has(r)) continue;
      const norm = normalizeRoleSynonym(r);
      if (norm === 'none') {
        if (isFocusableForAria(el) || hasGlobalAriaAttr(el)) continue;
        return 'none';
      }
      if (norm === 'region' || norm === 'form') {
        if (!hasAuthorName(el, true)) continue;
      }
      return norm;
    }
    return null;
  }

  function isInSectioningForLandmark(el, includeMain) {
    for (let p = parentElementFlat(el); p; p = parentElementFlat(p)) {
      const t = p.localName;
      if (t === 'article' || t === 'aside' || t === 'nav' || t === 'section') return true;
      if (includeMain && t === 'main') return true;
      const r = getRawExplicitRole(p);
      if (r === 'article' || r === 'complementary' || r === 'navigation' || r === 'region') return true;
      if (includeMain && r === 'main') return true;
    }
    return false;
  }

  function computeThRole(th) {
    const scope = (th.getAttribute('scope') || '').toLowerCase();
    if (scope === 'row' || scope === 'rowgroup') return 'rowheader';
    if (scope === 'col' || scope === 'colgroup') return 'columnheader';
    const tr = parentElementFlat(th);
    if (tr && tr.localName === 'tr') {
      const sec = parentElementFlat(tr);
      if (sec && sec.localName === 'thead') return 'columnheader';
      let hasTd = false;
      for (let c = tr.firstElementChild; c; c = c.nextElementSibling) {
        if (c.localName === 'td') { hasTd = true; break; }
      }
      if (hasTd) return 'rowheader';
    }
    return 'columnheader';
  }

  function computeImplicitRole(el) {
    if (el.namespaceURI === SVG_NS) {
      const tag = el.localName;
      if (tag === 'a') {
        if (el.hasAttribute('href') || el.hasAttributeNS(XLINK_NS, 'href') || el.hasAttribute('xlink:href')) return 'link';
        return 'generic';
      }
      if (tag === 'image') return 'image';
      if (tag === 'g' || tag === 'foreignObject' || tag === 'foreignobject') {
        const hasTitleChild = Array.from(el.children).some(c => c.namespaceURI === SVG_NS && c.localName === 'title' && trimAsciiWs(c.textContent) !== '');
        if (hasAuthorName(el, false) || hasGlobalAriaAttr(el) || isFocusableForAria(el) || hasTitleChild) return 'group';
        return 'generic';
      }
      if (tag === 'svg') return 'graphics-document';
      if (tag === 'circle' || tag === 'ellipse' || tag === 'line' || tag === 'path' || tag === 'polygon' || tag === 'polyline' || tag === 'rect' || tag === 'use') {
        const hasTitleChild = Array.from(el.children).some(c => c.namespaceURI === SVG_NS && c.localName === 'title' && trimAsciiWs(c.textContent) !== '');
        if (hasAuthorName(el, false) || hasGlobalAriaAttr(el) || isFocusableForAria(el) || hasTitleChild) return 'graphics-symbol';
        return 'none';
      }
      return 'generic';
    }

    const tag = el.localName;
    switch (tag) {
      case 'a':
      case 'area':
        return el.hasAttribute('href') ? 'link' : 'generic';
      case 'address':
      case 'details':
      case 'fieldset':
      case 'hgroup':
      case 'optgroup':
        return 'group';
      case 'article': return 'article';
      case 'aside':
        if (isInSectioningForLandmark(el, false) && !hasAuthorName(el, true)) return 'generic';
        return 'complementary';
      case 'blockquote': return 'blockquote';
      case 'button': return 'button';
      case 'summary': {
        const p = parentElementFlat(el);
        if (p && p.localName === 'details') {
          let first = p.firstElementChild;
          while (first && first.localName !== 'summary') first = first.nextElementSibling;
          if (first === el) return 'button';
        }
        return 'generic';
      }
      case 'caption': {
        const tbl = closestTable(el);
        if (!tbl) return 'generic';
        const tr = computeRole(tbl);
        if (tr === 'none') return 'none';
        return 'caption';
      }
      case 'code': return 'code';
      case 'dd': return 'definition';
      case 'del':
      case 's': return 'deletion';
      case 'dfn':
      case 'dt': return 'term';
      case 'dialog': return 'dialog';
      case 'em': return 'emphasis';
      case 'figure': return 'figure';
      case 'footer':
        return isInSectioningForLandmark(el, true) ? 'generic' : 'contentinfo';
      case 'header':
        return isInSectioningForLandmark(el, true) ? 'generic' : 'banner';
      case 'form':
        return hasAuthorName(el, true) ? 'form' : 'generic';
      case 'h1': case 'h2': case 'h3': case 'h4': case 'h5': case 'h6':
        return 'heading';
      case 'hr': return 'separator';
      case 'img': {
        if (el.hasAttribute('alt') && el.getAttribute('alt') === '' && !hasAuthorName(el, false) && !isFocusableForAria(el)) {
          return 'none';
        }
        return 'image';
      }
      case 'input': {
        const ty = (el.getAttribute('type') || 'text').toLowerCase();
        switch (ty) {
          case 'hidden': return 'none';
          case 'button': case 'submit': case 'reset': case 'image': return 'button';
          case 'checkbox': return el.hasAttribute('switch') ? 'switch' : 'checkbox';
          case 'radio': return 'radio';
          case 'range': return 'slider';
          case 'number': return 'spinbutton';
          case 'search': return hasValidDatalist(el) ? 'combobox' : 'searchbox';
          case 'color': case 'date': case 'datetime-local': case 'file': case 'month': case 'time': case 'week':
            return 'generic';
          default:
            return hasValidDatalist(el) ? 'combobox' : 'textbox';
        }
      }
      case 'ins': return 'insertion';
      case 'li': {
        const p = parentElementFlat(el);
        if (p && (p.localName === 'ul' || p.localName === 'ol' || p.localName === 'menu' || computeRole(p) === 'list')) {
          if (computeRole(p) === 'none') return 'none';
          return 'listitem';
        }
        return 'generic';
      }
      case 'main': return 'main';
      case 'mark': return 'mark';
      case 'math': return 'math';
      case 'menu':
      case 'ol':
      case 'ul': return 'list';
      case 'meter': return 'meter';
      case 'nav': return 'navigation';
      case 'option': {
        let p = parentElementFlat(el);
        while (p && p.localName === 'optgroup') p = parentElementFlat(p);
        if (p && (p.localName === 'select' || p.localName === 'datalist')) return 'option';
        return 'generic';
      }
      case 'output': return 'status';
      case 'p': return 'paragraph';
      case 'progress': return 'progressbar';
      case 'search': return 'search';
      case 'section':
        return hasAuthorName(el, true) ? 'region' : 'generic';
      case 'select': {
        const size = parseInt(el.getAttribute('size'), 10);
        return (el.hasAttribute('multiple') || (!Number.isNaN(size) && size > 1)) ? 'listbox' : 'combobox';
      }
      case 'strong': return 'strong';
      case 'sub': return 'subscript';
      case 'sup': return 'superscript';
      case 'table': return 'table';
      case 'tbody':
      case 'thead':
      case 'tfoot': {
        const tbl = closestTable(el);
        if (!tbl) return 'generic';
        if (computeRole(tbl) === 'none') return 'none';
        return 'rowgroup';
      }
      case 'tr': {
        const tbl = closestTable(el);
        if (!tbl) return 'generic';
        if (computeRole(tbl) === 'none') return 'none';
        return 'row';
      }
      case 'td': {
        const tbl = closestTable(el);
        if (!tbl) return 'generic';
        const tr = computeRole(tbl);
        if (tr === 'none') return 'none';
        if (tr === 'grid' || tr === 'treegrid') return 'gridcell';
        return 'cell';
      }
      case 'th': {
        const tbl = closestTable(el);
        if (!tbl) return 'generic';
        if (computeRole(tbl) === 'none') return 'none';
        return computeThRole(el);
      }
      case 'textarea': return 'textbox';
      case 'time': return 'time';
      default: return 'generic';
    }
  }

  function computeRole(el) {
    if (!el || el.nodeType !== 1) return '';
    const explicit = getRawExplicitRole(el);
    if (explicit !== null) return explicit;
    return computeImplicitRole(el);
  }

  // Collect CSS rules from <style> tags (for ::before / ::after content and counters,
  // since getComputedStyle(el, '::before') stands in the element's own style).
  function parseStyleRules() {
    const rules = [];
    const styles = document.querySelectorAll('style');
    for (let s = 0; s < styles.length; s++) {
      let css = (styles[s].textContent || '').replace(/\/\*[\s\S]*?\*\//g, '');
      const re = /([^{}@]+)\{([^{}]*)\}/g;
      let m;
      while ((m = re.exec(css)) !== null) {
        const selectors = m[1].split(',').map(x => x.trim()).filter(Boolean);
        const body = m[2];
        const decls = [];
        // Split declarations on ';' outside quotes.
        let cur = '', inQ = null, esc = false;
        for (let i = 0; i < body.length; i++) {
          const ch = body[i];
          if (esc) { cur += ch; esc = false; continue; }
          if (inQ) {
            cur += ch;
            if (ch === '\\') esc = true;
            else if (ch === inQ) inQ = null;
          } else {
            if (ch === '"' || ch === "'") { inQ = ch; cur += ch; }
            else if (ch === ';') { if (cur.trim()) decls.push(cur.trim()); cur = ''; }
            else cur += ch;
          }
        }
        if (cur.trim()) decls.push(cur.trim());
        const map = {};
        for (let d = 0; d < decls.length; d++) {
          const colon = decls[d].indexOf(':');
          if (colon > 0) {
            const prop = decls[d].slice(0, colon).trim().toLowerCase();
            const val = decls[d].slice(colon + 1).trim();
            map[prop] = val;
          }
        }
        for (let i = 0; i < selectors.length; i++) {
          rules.push({ selector: selectors[i], props: map });
        }
      }
    }
    return rules;
  }

  function selectorMatchesEl(el, sel) {
    // Handle :dir(rtl) / :dir(ltr) which some engines' matches() may not support.
    let dirReq = null;
    const cleaned = sel.replace(/:dir\(\s*(rtl|ltr)\s*\)/gi, (_, d) => {
      dirReq = d.toLowerCase();
      return '';
    }).trim() || '*';
    if (dirReq) {
      let dir = 'ltr';
      for (let n = el; n; n = parentElementFlat(n)) {
        const a = (n.getAttribute && n.getAttribute('dir') || '').toLowerCase();
        if (a === 'rtl' || a === 'ltr') { dir = a; break; }
      }
      if (dir !== dirReq) return false;
    }
    try { return el.matches(cleaned); } catch (e) { return false; }
  }

  function evalCounterOps(el, rules, pseudo) {
    const counters = Object.create(null);
    const applyOps = (props) => {
      if (props['counter-reset']) {
        const toks = props['counter-reset'].trim().split(/\s+/);
        for (let i = 0; i < toks.length; i++) {
          const name = toks[i];
          if (!name || name === 'none') continue;
          const n = i + 1 < toks.length && /^-?\d+$/.test(toks[i + 1]) ? parseInt(toks[++i], 10) : 0;
          counters[name] = n;
        }
      }
      if (props['counter-set']) {
        const toks = props['counter-set'].trim().split(/\s+/);
        for (let i = 0; i < toks.length; i++) {
          const name = toks[i];
          if (!name || name === 'none') continue;
          const n = i + 1 < toks.length && /^-?\d+$/.test(toks[i + 1]) ? parseInt(toks[++i], 10) : 0;
          counters[name] = n;
        }
      }
      if (props['counter-increment']) {
        const toks = props['counter-increment'].trim().split(/\s+/);
        for (let i = 0; i < toks.length; i++) {
          const name = toks[i];
          if (!name || name === 'none') continue;
          const n = i + 1 < toks.length && /^-?\d+$/.test(toks[i + 1]) ? parseInt(toks[++i], 10) : 1;
          counters[name] = (counters[name] || 0) + n;
        }
      }
    };
    const matchProps = (target, wantPseudo) => {
      const merged = {};
      for (let i = 0; i < rules.length; i++) {
        const r = rules[i];
        const pm = r.selector.match(/^(.*?)::(before|after)$/i);
        if (wantPseudo) {
          if (!pm || ('::' + pm[2].toLowerCase()) !== wantPseudo) continue;
          if (selectorMatchesEl(target, pm[1].trim() || '*')) Object.assign(merged, r.props);
        } else {
          if (pm) continue;
          if (selectorMatchesEl(target, r.selector)) Object.assign(merged, r.props);
        }
      }
      return merged;
    };
    // Walk ancestors (top-down) and preceding siblings of `el` to compute counter values.
    const chain = [];
    for (let n = el; n; n = parentElementFlat(n)) chain.push(n);
    chain.reverse();
    for (let c = 0; c < chain.length; c++) {
      const node = chain[c];
      if (c > 0 && node.parentElement) {
        // Apply counter increments from preceding element siblings and their ::before/::after.
        for (let sib = node.parentElement.firstElementChild; sib && sib !== node; sib = sib.nextElementSibling) {
          applyOps(matchProps(sib, null));
          applyOps(matchProps(sib, '::before'));
          applyOps(matchProps(sib, '::after'));
        }
      }
      applyOps(matchProps(node, null));
      if (node !== el) applyOps(matchProps(node, '::before'));
    }
    applyOps(matchProps(el, pseudo));
    return counters;
  }

  function evalContentValue(raw, el, counters) {
    if (!raw || raw === 'none' || raw === 'normal') return '';
    let inStr = null, esc = false, slashIdx = -1;
    for (let i = 0; i < raw.length; i++) {
      const ch = raw[i];
      if (esc) { esc = false; continue; }
      if (inStr) {
        if (ch === '\\') esc = true;
        else if (ch === inStr) inStr = null;
      } else {
        if (ch === '"' || ch === "'") inStr = ch;
        else if (ch === '/') { slashIdx = i; break; }
      }
    }
    const part = slashIdx >= 0 ? raw.slice(slashIdx + 1).trim() : raw.trim();
    if (!part) return '';
    let out = '';
    let i = 0;
    while (i < part.length) {
      const ch = part[i];
      if (ch === '"' || ch === "'") {
        const q = ch; i++;
        while (i < part.length && part[i] !== q) {
          if (part[i] === '\\' && i + 1 < part.length) { out += part[i + 1]; i += 2; }
          else { out += part[i]; i++; }
        }
        i++;
      } else if (part.slice(i, i + 5) === 'attr(') {
        const close = part.indexOf(')', i + 5);
        if (close > i + 5) {
          const attrName = part.slice(i + 5, close).trim();
          out += el.getAttribute(attrName) || '';
          i = close + 1;
        } else { i++; }
      } else if (part.slice(i, i + 8) === 'counter(') {
        const close = part.indexOf(')', i + 8);
        if (close > i + 8) {
          const cname = part.slice(i + 8, close).split(',')[0].trim();
          out += String(counters[cname] != null ? counters[cname] : 0);
          i = close + 1;
        } else { i++; }
      } else {
        i++;
      }
    }
    return out;
  }

  // Parse CSS generated content (`::before` / `::after`), including
  // CSS Content Level 3 alternative text (`content: "foo" / "alt"`), attr(), and counter().
  function parsePseudoContent(el, pseudo, ctx) {
    try {
      const rules = ctx && ctx.styleRules ? ctx.styleRules : parseStyleRules();
      if (ctx && !ctx.styleRules) ctx.styleRules = rules;
      const merged = {};
      for (let i = 0; i < rules.length; i++) {
        const r = rules[i];
        const pm = r.selector.match(/^(.*?)::(before|after)$/i);
        if (!pm || ('::' + pm[2].toLowerCase()) !== pseudo) continue;
        const baseSel = pm[1].trim() || '*';
        if (selectorMatchesEl(el, baseSel)) {
          Object.assign(merged, r.props);
        }
      }
      if (merged.display === 'none' || merged.visibility === 'hidden' || merged.visibility === 'collapse') return '';
      let raw = merged.content || '';
      if (!raw) {
        const cs = getComputedStyle(el, pseudo);
        if (cs && cs.display !== 'none' && cs.visibility !== 'hidden' && cs.visibility !== 'collapse') {
          raw = cs.content || '';
        }
      }
      if (!raw || raw === 'none' || raw === 'normal') return '';
      const counters = raw.includes('counter(') ? evalCounterOps(el, rules, pseudo) : Object.create(null);
      const val = evalContentValue(raw, el, counters);
      // If `counter(...)` was used without explicit whitespace, add separator when alt-text is non-empty
      if (val && raw.includes('counter(') && !/[\t\n\f\r ]$/.test(val) && pseudo === '::before') {
        return val + ' ';
      }
      return val;
    } catch (e) {
      return '';
    }
  }

  function applyTextTransform(el, text) {
    if (!text) return text;
    try {
      const tt = (getComputedStyle(el).textTransform || '').toLowerCase();
      if (tt === 'uppercase') return text.toUpperCase();
      if (tt === 'lowercase') return text.toLowerCase();
      if (tt === 'capitalize') {
        return text.replace(/(^|[\t\n\f\r \u00A0])(\S)/g, (_, sp, ch) => sp + ch.toUpperCase());
      }
    } catch (e) {}
    return text;
  }

  function isLabelableElement(el) {
    const tag = el.localName;
    if (tag === 'button' || tag === 'meter' || tag === 'output' || tag === 'progress' || tag === 'select' || tag === 'textarea') return true;
    if (tag === 'input' && (el.getAttribute('type') || 'text').toLowerCase() !== 'hidden') return true;
    return false;
  }

  function getAssociatedLabels(el) {
    if (!isLabelableElement(el)) return [];
    const root = el.getRootNode ? el.getRootNode() : document;
    const labels = [];
    const allLabels = root.querySelectorAll ? root.querySelectorAll('label') : [];
    const id = el.getAttribute('id');
    for (let i = 0; i < allLabels.length; i++) {
      const lbl = allLabels[i];
      if (lbl.hasAttribute('for')) {
        if (id && lbl.getAttribute('for') === id) labels.push(lbl);
      } else if (lbl.contains(el)) {
        // Check `el` is the first labelable descendant of `lbl`.
        let firstCtrl = null;
        const walk = n => {
          for (let c = n.firstElementChild; c && !firstCtrl; c = c.nextElementSibling) {
            if (isLabelableElement(c)) { firstCtrl = c; return; }
            walk(c);
          }
        };
        walk(lbl);
        if (firstCtrl === el) labels.push(lbl);
      }
    }
    return labels;
  }

  function isBlockLikeElement(el) {
    if (!el || el.nodeType !== 1) return false;
    const tag = el.localName;
    if (tag === 'br') return true;
    try {
      const d = getComputedStyle(el).display;
      if (!d) return false;
      if (d === 'inline' || d === 'contents') return false;
      return true;
    } catch (e) {
      return false;
    }
  }

  function embeddedControlValue(el) {
    const tag = el.localName;
    const role = computeRole(el);
    if (tag === 'textarea') return el.value || '';
    if (tag === 'input') {
      const ty = (el.getAttribute('type') || 'text').toLowerCase();
      if (ty === 'checkbox' || ty === 'radio' || ty === 'button' || ty === 'submit' || ty === 'reset' || ty === 'image' || ty === 'hidden') {
        return null;
      }
      return el.value || '';
    }
    if (tag === 'select') {
      const opts = el.selectedOptions && el.selectedOptions.length ? Array.from(el.selectedOptions)
        : (el.options && el.selectedIndex >= 0 ? [el.options[el.selectedIndex]] : []);
      return opts.map(o => normalizeAccText(o.textContent)).filter(Boolean).join(' ');
    }
    if (role === 'textbox') {
      return normalizeAccText(el.textContent);
    }
    if (role === 'combobox') {
      const selected = el.querySelector('[role="option"][aria-selected="true"]');
      if (selected) return normalizeAccText(selected.textContent);
      return normalizeAccText(el.textContent);
    }
    if (role === 'listbox') {
      const selected = el.querySelectorAll('[role="option"][aria-selected="true"]');
      if (selected.length) {
        return Array.from(selected).map(o => normalizeAccText(o.textContent)).filter(Boolean).join(' ');
      }
      return '';
    }
    if (role === 'slider' || role === 'spinbutton' || role === 'progressbar' || role === 'meter') {
      if (el.hasAttribute('aria-valuetext')) return el.getAttribute('aria-valuetext');
      if (el.hasAttribute('aria-valuenow')) return el.getAttribute('aria-valuenow');
      if (typeof el.value === 'string' && el.value !== '') return el.value;
      return '';
    }
    return null;
  }

  function computeSubtreeText(el, ctx) {
    let acc = '';
    const appendChunk = (chunk, sep) => {
      if (!chunk) return;
      if (sep && acc && !/[\t\n\f\r ]$/.test(acc) && !/^[\t\n\f\r ]/.test(chunk)) {
        acc += ' ';
      }
      acc += chunk;
    };

    const before = parsePseudoContent(el, '::before', ctx);
    if (before) appendChunk(before, false);

    let children;
    if (el.localName === 'slot') {
      const assigned = typeof el.assignedNodes === 'function' ? el.assignedNodes({ flatten: true }) : [];
      children = assigned.length ? assigned : Array.from(el.childNodes);
    } else if (el.shadowRoot) {
      children = Array.from(el.shadowRoot.childNodes);
    } else {
      children = Array.from(el.childNodes);
    }

    for (let i = 0; i < children.length; i++) {
      const child = children[i];
      if (child.nodeType === 3) {
        // Text node: skip if parent itself is visibility:hidden/collapse and not forceHidden
        if (!ctx.visibilitySkippedSelf) {
          appendChunk(applyTextTransform(el, collapseAsciiWs(child.nodeValue || '')), false);
        }
      } else if (child.nodeType === 1) {
        if (ctx.skipElement && child === ctx.skipElement) continue;
        if (child.localName === 'br') {
          appendChunk(' ', false);
          continue;
        }
        const block = isBlockLikeElement(child);
        const childText = computeAccName(child, {
          inLabelledBy: ctx.inLabelledBy,
          forceHidden: ctx.forceHidden,
          isRecursive: true,
          visited: ctx.visited,
          referenced: ctx.referenced,
          styleRules: ctx.styleRules,
          root: ctx.root,
          skipElement: ctx.skipElement,
        });
        if (childText !== '') {
          appendChunk(childText, block);
          if (block && !/[\t\n\f\r ]$/.test(acc)) acc += ' ';
        }
      }
    }

    const after = parsePseudoContent(el, '::after', ctx);
    if (after) appendChunk(after, false);

    return acc;
  }

  function computeAccName(el, ctx) {
    if (!el || el.nodeType !== 1) return '';
    if (ctx.visited.has(el)) return '';
    if (ctx.isRecursive && el !== ctx.root && ctx.referenced && ctx.referenced.has(el)) return '';

    const tag = el.localName;
    if (tag === 'script' || tag === 'style' || tag === 'template' || tag === 'head' || tag === 'noscript') return '';
    if (tag === 'title' && el.namespaceURI !== SVG_NS) return '';

    // Step 2A: Hidden Not Referenced
    let visibilitySkippedSelf = false;
    if (!ctx.forceHidden) {
      if (isAriaHidden(el) || el.hasAttribute('hidden')) return '';
      let disp = '', vis = '';
      try {
        const cs = getComputedStyle(el);
        disp = cs.display;
        vis = cs.visibility;
      } catch (e) {}
      if (disp === 'none') return '';
      if (vis === 'hidden' || vis === 'collapse') {
        visibilitySkippedSelf = true;
      }
    }

    const role = computeRole(el);

    // Step 2B: aria-labelledby
    if (!ctx.inLabelledBy && el.hasAttribute('aria-labelledby')) {
      const ids = trimAsciiWs(el.getAttribute('aria-labelledby')).split(/[\t\n\f\r ]+/).filter(Boolean);
      const seenIds = new Set();
      const parts = [];
      for (const id of ids) {
        if (seenIds.has(id)) continue;
        seenIds.add(id);
        const target = resolveIdInRoot(el, id);
        if (!target) continue;
        if (ctx.referenced && target !== el) ctx.referenced.add(target);
        const nextVisited = new Set(ctx.visited);
        if (target !== el) nextVisited.add(el);
        const targetHidden = isElementHiddenForAccName(target);
        const text = computeAccName(target, {
          inLabelledBy: true,
          forceHidden: targetHidden,
          isRecursive: true,
          visited: nextVisited,
          referenced: ctx.referenced,
          styleRules: ctx.styleRules,
          root: target,
          skipElement: null,
        });
        const norm = normalizeAccText(text);
        if (norm !== '') parts.push(norm);
      }
      const joined = normalizeAccText(parts.join(' '));
      if (joined !== '') return joined;
    }

    // Step 2C: Embedded control (when traversing recursively for another node's name)
    if (ctx.isRecursive && el !== ctx.root) {
      const embedded = embeddedControlValue(el);
      if (embedded !== null) {
        return embedded;
      }
    }

    // Step 2D: aria-label
    if (tag !== 'slot' && el.hasAttribute('aria-label')) {
      const v = normalizeAccText(el.getAttribute('aria-label'));
      if (v !== '' && (!visibilitySkippedSelf || el === ctx.root)) {
        return v;
      }
    }

    // Step 2E: Host Language Label
    if (el.namespaceURI === SVG_NS) {
      // Direct <title> child
      for (let c = el.firstElementChild; c; c = c.nextElementSibling) {
        if (c.namespaceURI === SVG_NS && c.localName === 'title') {
          const t = normalizeAccText(c.textContent);
          if (t !== '') return t;
        }
      }
      if (tag === 'a') {
        const xt = el.getAttributeNS(XLINK_NS, 'title') || el.getAttribute('xlink:title');
        if (xt && trimAsciiWs(xt) !== '') return normalizeAccText(xt);
      }
    } else {
      if (tag === 'img' || tag === 'area') {
        if (el.hasAttribute('alt')) {
          const alt = el.getAttribute('alt');
          if (alt === '') return '';
          return normalizeAccText(alt);
        }
      }
      if (tag === 'input') {
        const ty = (el.getAttribute('type') || 'text').toLowerCase();
        if (ty === 'button' || ty === 'submit' || ty === 'reset') {
          if (el.hasAttribute('value')) return normalizeAccText(el.getAttribute('value'));
          if (ty === 'submit') return 'Submit';
          if (ty === 'reset') return 'Reset';
        }
        if (ty === 'image') {
          if (el.hasAttribute('alt') && trimAsciiWs(el.getAttribute('alt')) !== '') return normalizeAccText(el.getAttribute('alt'));
          if (el.hasAttribute('value') && trimAsciiWs(el.getAttribute('value')) !== '') return normalizeAccText(el.getAttribute('value'));
          if (el.hasAttribute('title') && trimAsciiWs(el.getAttribute('title')) !== '') return normalizeAccText(el.getAttribute('title'));
          return 'Submit';
        }
      }
      if (isLabelableElement(el)) {
        const labels = getAssociatedLabels(el);
        if (labels.length) {
          const parts = [];
          const nextVisited = new Set(ctx.visited);
          nextVisited.add(el);
          for (const lbl of labels) {
            const t = computeAccName(lbl, {
              inLabelledBy: ctx.inLabelledBy,
              forceHidden: ctx.forceHidden,
              isRecursive: true,
              visited: nextVisited,
              referenced: ctx.referenced,
              styleRules: ctx.styleRules,
              root: lbl,
              skipElement: el,
            });
            const norm = normalizeAccText(t);
            if (norm !== '') parts.push(norm);
          }
          const joined = normalizeAccText(parts.join(' '));
          if (joined !== '') return joined;
        }
      }
      if (tag === 'fieldset') {
        for (let c = el.firstElementChild; c; c = c.nextElementSibling) {
          if (c.localName === 'legend') {
            const nextVisited = new Set(ctx.visited);
            nextVisited.add(el);
            const t = normalizeAccText(computeAccName(c, {
              inLabelledBy: ctx.inLabelledBy,
              forceHidden: ctx.forceHidden,
              isRecursive: true,
              visited: nextVisited,
              referenced: ctx.referenced,
              styleRules: ctx.styleRules,
              root: c,
              skipElement: null,
            }));
            if (t !== '') return t;
            break;
          }
        }
      }
      if (tag === 'table') {
        for (let c = el.firstElementChild; c; c = c.nextElementSibling) {
          if (c.localName === 'caption') {
            const nextVisited = new Set(ctx.visited);
            nextVisited.add(el);
            const t = normalizeAccText(computeAccName(c, {
              inLabelledBy: ctx.inLabelledBy,
              forceHidden: ctx.forceHidden,
              isRecursive: true,
              visited: nextVisited,
              referenced: ctx.referenced,
              styleRules: ctx.styleRules,
              root: c,
              skipElement: null,
            }));
            if (t !== '') return t;
            break;
          }
        }
      }
      if (tag === 'figure') {
        for (let c = el.firstElementChild; c; c = c.nextElementSibling) {
          if (c.localName === 'figcaption') {
            const nextVisited = new Set(ctx.visited);
            nextVisited.add(el);
            const t = normalizeAccText(computeAccName(c, {
              inLabelledBy: ctx.inLabelledBy,
              forceHidden: ctx.forceHidden,
              isRecursive: true,
              visited: nextVisited,
              referenced: ctx.referenced,
              styleRules: ctx.styleRules,
              root: c,
              skipElement: null,
            }));
            if (t !== '') return t;
            break;
          }
        }
      }
    }

    // Step 2F: Name From Content
    const allowContent = ctx.isRecursive
      || NAME_FROM_CONTENT_ROLES.has(role)
      || tag === 'label' || tag === 'legend' || tag === 'caption' || tag === 'figcaption';
    if (allowContent) {
      const nextVisited = new Set(ctx.visited);
      nextVisited.add(el);
      const sub = computeSubtreeText(el, {
        inLabelledBy: ctx.inLabelledBy,
        forceHidden: ctx.forceHidden,
        visited: nextVisited,
        referenced: ctx.referenced,
        styleRules: ctx.styleRules,
        root: ctx.root,
        skipElement: ctx.skipElement,
        visibilitySkippedSelf,
      });
      if (ctx.isRecursive ? sub !== '' : trimAsciiWs(sub) !== '') {
        return ctx.isRecursive ? sub : normalizeAccText(sub);
      }
    }

    // Step 2I: Tooltip (title) & placeholder fallback
    if (!visibilitySkippedSelf && el.hasAttribute('title')) {
      const title = normalizeAccText(el.getAttribute('title'));
      if (title !== '') return title;
    }
    if (!visibilitySkippedSelf && (tag === 'input' || tag === 'textarea') && el.hasAttribute('placeholder')) {
      const ph = normalizeAccText(el.getAttribute('placeholder'));
      if (ph !== '') return ph;
    }
    return '';
  }

  internal.get_computed_role = async function (element) {
    if (!element || element.nodeType !== 1) return '';
    return computeRole(element);
  };

  internal.get_computed_label = async function (element) {
    if (!element || element.nodeType !== 1) return '';
    return normalizeAccText(computeAccName(element, {
      inLabelledBy: false,
      forceHidden: false,
      isRecursive: false,
      visited: new Set(),
      referenced: new Set(),
      styleRules: parseStyleRules(),
      root: element,
      skipElement: null,
    }));
  };

  internal.delete_all_cookies = async function (context) {
    if (context && context !== window && context !== window.top) {
      throw new Error('testdriver: other browsing contexts are not supported');
    }
    if (typeof ui.deleteAllCookies === 'function') {
      ui.deleteAllCookies();
    }
  };
})();
