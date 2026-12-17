// The debug server's `/elements` and `/click?element=N`: the page's
// controls as a numbered table, with where to click each one in window
// pixels. Run in the page through `/eval`'s path (debug_server.rs), as one
// expression; it defines no globals and changes nothing on the page, except
// that `pick` scrolls the chosen control into view, as a user would.
//
// P = { ox, oy, ps, all, json, pick, name, force }:
//   ox, oy  where the page's viewport starts in the window, in window pixels
//   ps      window pixels per CSS pixel (window scale × zoom)
//   all     list controls outside the viewport too
//   json    answer JSON instead of a text table
//   pick    the number of the control to find for a click (1-based)
//   name    if given, the picked control's name must contain it
//   force   pick a covered control anyway
//
// Roles follow HTML-AAM's implicit roles; names follow a subset of
// "Accessible Name and Description Computation 1.2" §4.3: CSS generated
// content, aria-owns, closed shadow roots and cross-origin frames are left out. Numbers count every control in
// document order, in view or not, so a number stays the same while the
// page does not change.
(function (P) {
  const clean = s => String(s == null ? '' : s).replace(/\s+/g, ' ').trim();
  const cut = (s, n) => (s.length > n ? s.slice(0, n - 1) + '…' : s);
  const attr = (el, a) => (el.getAttribute ? el.getAttribute(a) : null);
  const style = el => {
    try { return (el.ownerDocument.defaultView || window).getComputedStyle(el); } catch (e) { return null; }
  };
  const tag = el => (el.localName || '').toLowerCase();

  // Roles a person can act on.
  const ACTIONABLE = new Set(['button', 'link', 'checkbox', 'radio', 'tab', 'menuitem', 'menuitemcheckbox', 'menuitemradio',
    'option', 'switch', 'textbox', 'searchbox', 'combobox', 'listbox', 'slider', 'spinbutton', 'treeitem', 'gridcell',
    'scrollbar', 'color', 'date', 'datetime-local', 'month', 'time', 'week', 'file', 'video', 'audio', 'iframe']);
  // Roles whose name may come from their content (accname §4.3 step 2F; ARIA 1.2 "name from: contents").
  const FROM_CONTENT = new Set(['button', 'link', 'checkbox', 'radio', 'tab', 'menuitem', 'menuitemcheckbox', 'menuitemradio',
    'option', 'switch', 'treeitem', 'gridcell', 'cell', 'columnheader', 'rowheader', 'row', 'heading', 'tooltip', 'clickable']);

  // HTML-AAM §4 implicit roles, for the elements that take part here.
  function role(el) {
    const given = clean(attr(el, 'role')).split(' ')[0];
    if (given && given !== 'none' && given !== 'presentation' && given !== 'generic') return given;
    const t = tag(el);
    if (t === 'a' || t === 'area') return el.hasAttribute('href') ? 'link' : '';
    if (t === 'button' || t === 'summary') return 'button';
    if (t === 'select') return el.multiple || el.size > 1 ? 'listbox' : 'combobox';
    if (t === 'textarea') return 'textbox';
    if (t === 'option') return 'option';
    if (t === 'input') {
      const type = clean(attr(el, 'type') || 'text').toLowerCase();
      switch (type) {
        case 'hidden': return '';
        case 'button': case 'submit': case 'reset': case 'image': return 'button';
        case 'checkbox': return 'checkbox';
        case 'radio': return 'radio';
        case 'range': return 'slider';
        case 'number': return 'spinbutton';
        case 'search': return el.hasAttribute('list') ? 'combobox' : 'searchbox';
        // No ARIA role; say what it is.
        case 'color': case 'date': case 'datetime-local': case 'month': case 'time': case 'week': case 'file': return type;
        default: return el.hasAttribute('list') ? 'combobox' : 'textbox';
      }
    }
    if (t === 'video' || t === 'audio') return el.hasAttribute('controls') ? t : '';
    if (t === 'iframe') return 'iframe';
    if (el.isContentEditable && !(el.parentElement && el.parentElement.isContentEditable)) return 'textbox';
    return '';
  }

  // Whether a node is left out of a name (accname §4.3 step 2A).
  function hidden(el) {
    if (attr(el, 'aria-hidden') === 'true') return true;
    const s = style(el);
    return !!s && (s.display === 'none' || s.visibility === 'hidden');
  }

  // A control's value, as used inside another element's name (step 2E).
  function embeddedValue(el, r) {
    if (r === 'textbox' || r === 'searchbox') return tag(el) === 'input' || tag(el) === 'textarea' ? el.value : el.textContent;
    if (r === 'combobox' || r === 'listbox') return selectedText(el);
    if (r === 'slider' || r === 'spinbutton') return attr(el, 'aria-valuetext') || attr(el, 'aria-valuenow') || el.value || '';
    return null;
  }

  function selectedText(el) {
    if (tag(el) === 'select') {
      const opts = Array.from(el.options || []).filter(o => o.selected);
      return opts.map(o => clean(o.text)).join(', ');
    }
    return tag(el) === 'input' ? el.value : '';
  }

  // Text from an element's content (step 2F), with its children's names.
  function contentText(node, seen) {
    let out = '';
    const appendChild = c => {
      if (c.nodeType === 3) { out += c.data; return; }
      if (c.nodeType !== 1 || seen.has(c) || hidden(c)) return;
      seen.add(c);
      const part = name(c, seen, true);
      const s = style(c);
      const block = s && s.display && !String(s.display).startsWith('inline') && s.display !== 'contents';
      out += block ? ' ' + part + ' ' : part;
    };
    if (node.nodeType === 1 && tag(node) === 'slot' && typeof node.assignedNodes === 'function') {
      const assigned = node.assignedNodes({ flatten: true });
      if (assigned && assigned.length) {
        for (const c of assigned) appendChild(c);
        return out;
      }
    }
    if (node.shadowRoot) {
      out += contentText(node.shadowRoot, seen);
      return out;
    }
    for (let c = node.firstChild; c; c = c.nextSibling) appendChild(c);
    return out;
  }

  // The accessible name (accname §4.3, without CSS generated content and
  // without the tooltip/description steps).
  function name(el, seen, nested, given) {
    seen = seen || new Set([el]);
    const r = given || role(el);
    // 2B: aria-labelledby, when not already following one.
    if (!nested) {
      const ids = clean(attr(el, 'aria-labelledby'));
      if (ids) {
        const root = el.getRootNode ? el.getRootNode() : el.ownerDocument;
        const parts = ids.split(' ').map(id => (root.getElementById ? root.getElementById(id) : el.ownerDocument.getElementById(id)))
          .filter(Boolean).map(ref => clean(attr(ref, 'aria-label') || contentText(ref, new Set([ref]))));
        const joined = clean(parts.join(' '));
        if (joined) return joined;
      }
    }
    // 2C/2E: inside another name, a control gives its value.
    if (nested) {
      const v = embeddedValue(el, r);
      if (v != null && !attr(el, 'aria-label')) return clean(v);
    }
    const label = clean(attr(el, 'aria-label'));
    if (label) return label;
    // 2D: the host language's own label (HTML-AAM §4.1).
    const t = tag(el);
    if (t === 'input') {
      const type = clean(attr(el, 'type')).toLowerCase();
      if (type === 'button' || type === 'submit' || type === 'reset') return clean(el.value) || (type === 'submit' ? 'Submit' : type === 'reset' ? 'Reset' : '');
      if (type === 'image') return clean(attr(el, 'alt')) || clean(el.value) || 'Submit';
    }
    if ((t === 'input' || t === 'select' || t === 'textarea' || t === 'meter' || t === 'progress' || t === 'button') && el.labels && el.labels.length) {
      const parts = Array.from(el.labels).map(l => { const s = new Set([l, el]); return clean(contentText(l, s)); });
      const joined = clean(parts.join(' '));
      if (joined) return joined;
    }
    if (t === 'img' || t === 'area') { const alt = attr(el, 'alt'); if (alt != null) return clean(alt); }
    if (t === 'svg') { const title = el.querySelector && el.querySelector(':scope > title'); if (title) return clean(title.textContent); }
    if (t === 'iframe') { const title = clean(attr(el, 'title')); if (title) return title; }
    // 2F: from content.
    if (nested || FROM_CONTENT.has(r)) {
      const text = clean(contentText(el, seen));
      if (text) return text;
    }
    // 2I: the tooltip; then a field's placeholder (HTML-AAM).
    const title = clean(attr(el, 'title'));
    if (title) return title;
    return clean(attr(el, 'placeholder') || attr(el, 'aria-placeholder'));
  }

  function value(el, r) {
    const t = tag(el);
    if (t === 'input') {
      const type = clean(attr(el, 'type')).toLowerCase();
      if (type === 'password') return el.value ? '•'.repeat(Math.min(el.value.length, 8)) : '';
      if (['checkbox', 'radio', 'button', 'submit', 'reset', 'image', 'file'].includes(type)) return '';
      return el.value || '';
    }
    if (t === 'textarea') return el.value || '';
    if (t === 'select') return selectedText(el);
    if (r === 'textbox' && el.isContentEditable) return clean(el.textContent);
    return attr(el, 'aria-valuetext') || attr(el, 'aria-valuenow') || '';
  }

  function states(el, doc) {
    const s = [];
    if (el.disabled === true || attr(el, 'aria-disabled') === 'true') s.push('disabled');
    if (el.checked === true || attr(el, 'aria-checked') === 'true') s.push('checked');
    if (attr(el, 'aria-checked') === 'mixed' || el.indeterminate === true) s.push('mixed');
    let expanded = attr(el, 'aria-expanded');
    if (expanded == null && tag(el) === 'summary' && el.parentElement && tag(el.parentElement) === 'details') expanded = String(el.parentElement.open);
    if (expanded === 'true') s.push('expanded'); else if (expanded === 'false') s.push('collapsed');
    if (attr(el, 'aria-pressed') === 'true') s.push('pressed');
    if (attr(el, 'aria-selected') === 'true' || (tag(el) === 'option' && el.selected)) s.push('selected');
    if (el.required === true || attr(el, 'aria-required') === 'true') s.push('required');
    if (el.readOnly === true) s.push('readonly');
    let active = doc.activeElement;
    while (active && active.shadowRoot && active.shadowRoot.activeElement) active = active.shadowRoot.activeElement;
    if (active === el) s.push('focused');
    return s;
  }

  function describe(el) {
    if (!el || !el.localName) return String(el);
    let d = tag(el);
    if (el.id) d += '#' + el.id;
    const cls = clean(typeof el.className === 'string' ? el.className : attr(el, 'class')).split(' ').filter(Boolean).slice(0, 2);
    if (cls.length) d += '.' + cls.join('.');
    return d;
  }

  // Whether `hit` (from elementFromPoint) is `el`, inside it, or a shadow
  // host that `el` is inside (elementFromPoint stops at the host).
  function reaches(el, hit) {
    if (!hit) return false;
    if (hit === el || (el.contains && el.contains(hit))) return true;
    for (let n = el; n; ) {
      const root = n.getRootNode ? n.getRootNode() : null;
      n = root && root.host;
      if (n === hit) return true;
    }
    // A label's click goes to its control.
    for (let n = hit; n; n = n.parentElement) if (tag(n) === 'label' && n.control === el) return true;
    // An ancestor cannot paint over its child: this engine's hit test
    // sometimes answers the block around an inline link (docs/problems.md),
    // so that is not "covered" (unless it is the whole page).
    return tag(hit) !== 'html' && tag(hit) !== 'body' && !!hit.contains && hit.contains(el);
  }

  // The control's box in its frame's viewport, and the first of a few
  // points on it that is not under something else.
  function place(el, frame) {
    const doc = el.ownerDocument;
    const win = doc.defaultView || window;
    const r = el.getBoundingClientRect();
    const vw = win.innerWidth, vh = win.innerHeight;
    const left = Math.max(r.left, 0), right = Math.min(r.right, vw), top = Math.max(r.top, 0), bottom = Math.min(r.bottom, vh);
    const inView = right - left >= 1 && bottom - top >= 1;
    let point = null, covered = null;
    if (inView) {
      const xs = [0.5, 0.25, 0.75], ys = [0.5, 0.25, 0.75];
      outer: for (const fy of ys) for (const fx of xs) {
        const x = left + (right - left) * fx, y = top + (bottom - top) * fy;
        const hit = doc.elementFromPoint ? doc.elementFromPoint(x, y) : el;
        if (reaches(el, hit)) { point = [x, y]; covered = null; break outer; }
        if (!covered) { covered = describe(hit); point = point || [x, y]; }
      }
    }
    // Into the top document's viewport, then into window pixels.
    const at = (x, y) => [P.ox + (x + frame.x) * P.ps, P.oy + (y + frame.y) * P.ps];
    const box = at(r.left, r.top);
    return {
      rect: [box[0], box[1], r.width * P.ps, r.height * P.ps].map(Math.round),
      point: point && at(point[0], point[1]).map(Math.round),
      covered,
      inView: inView && frame.inView,
    };
  }

  // Every control, in document order: open shadow roots and same-origin
  // frames included.
  const found = [];
  function walk(root, frame) {
    const stack = [];
    for (let c = root.lastElementChild; c; c = c.previousElementSibling) stack.push([c, false]);
    while (stack.length) {
      const [el, inControl] = stack.pop();
      const s = style(el);
      if (s && s.display === 'none') continue;
      let r = role(el);
      // Elements with a click handler attribute, a pointer cursor where
      // their parent has none, or a tab stop: likely clickable, though
      // nothing in the markup says what they are.
      if (!r && !inControl) {
        const parentCursor = el.parentElement && style(el.parentElement);
        const pointer = s && s.cursor === 'pointer' && !(parentCursor && parentCursor.cursor === 'pointer');
        const tabStop = el.hasAttribute('tabindex') && Number(attr(el, 'tabindex')) >= 0;
        if (el.hasAttribute('onclick') || pointer || tabStop) r = 'clickable';
      }
      const control = r === 'clickable' || ACTIONABLE.has(r);
      if (control && !(s && s.visibility === 'hidden')) {
        const rect = el.getBoundingClientRect();
        if (rect.width >= 1 && rect.height >= 1) found.push({ el, role: r, frame });
      }
      if (tag(el) === 'iframe') {
        let inner = null;
        try { inner = el.contentDocument; } catch (e) { inner = null; }
        if (inner && inner.documentElement) {
          const fr = el.getBoundingClientRect();
          const inset = [el.clientLeft || 0, el.clientTop || 0];
          walk(inner, { x: frame.x + fr.left + inset[0], y: frame.y + fr.top + inset[1], inView: frame.inView, path: (frame.path ? frame.path + ' > ' : '') + describe(el) });
        }
        continue;
      }
      const kids = [];
      for (let c = el.lastElementChild; c; c = c.previousElementSibling) kids.push([c, inControl || control]);
      if (el.shadowRoot) for (let c = el.shadowRoot.lastElementChild; c; c = c.previousElementSibling) kids.push([c, inControl || control]);
      for (const k of kids) stack.push(k);
    }
  }
  walk(document, { x: 0, y: 0, inView: true, path: '' });

  function entry(i) {
    const f = found[i];
    const doc = f.el.ownerDocument;
    const where = place(f.el, f.frame);
    const e = { n: i + 1, role: f.role, name: cut(name(f.el, null, false, f.role), 120) };
    const v = value(f.el, f.role);
    if (v) e.value = cut(String(v), 80);
    const st = states(f.el, doc);
    if (st.length) e.states = st;
    if (f.role === 'link' && f.el.href) e.href = String(f.el.href);
    e.rect = where.rect;
    if (where.point) e.point = where.point;
    if (where.covered && !where.inView) where.covered = null;
    if (where.covered) e.covered_by = where.covered;
    if (!where.inView) e.offscreen = true;
    if (f.frame.path) e.frame = f.frame.path;
    if (f.role === 'clickable') e.guessed = true;
    return e;
  }

  // Scroll so that the control is in the middle of the viewport. Elements
  // that scroll their own overflow go first (scrollIntoView); the page then
  // scrolls here, within its scroll range, as CSSOM View's "scroll an
  // element into view" does: this engine's scrollIntoView goes to the
  // element's top without clamping, past the end of a short page
  // (docs/problems.md).
  function bringIntoView(el) {
    try { el.scrollIntoView({ block: 'center', inline: 'center' }); } catch (x) {}
    const doc = el.ownerDocument, win = doc.defaultView || window;
    const se = doc.scrollingElement || doc.documentElement;
    const r = el.getBoundingClientRect();
    const clamp = (v, max) => Math.max(0, Math.min(Math.max(0, max), v));
    const y = clamp(win.scrollY + r.top - (win.innerHeight - r.height) / 2, se.scrollHeight - win.innerHeight);
    const offX = r.left < 0 || r.right > win.innerWidth;
    const x = offX ? clamp(win.scrollX + r.left - (win.innerWidth - r.width) / 2, se.scrollWidth - win.innerWidth) : win.scrollX;
    try { win.scrollTo(x, y); } catch (e) {}
  }

  if (P.pick) {
    const i = P.pick - 1;
    if (!found[i]) return 'error: no element ' + P.pick + ' (the page has ' + found.length + ')';
    let e = entry(i);
    if (P.name && !e.name.toLowerCase().includes(String(P.name).toLowerCase()))
      return 'error: element ' + P.pick + ' is ' + e.role + ' "' + e.name + '", not "' + P.name + '" (the page changed? list /elements again)';
    if (e.offscreen || e.covered_by) {
      bringIntoView(found[i].el);
      e = entry(i);
    }
    if (!e.point) return 'error: element ' + P.pick + ' (' + e.role + ' "' + e.name + '") is not in view, even after scrolling to it';
    if (e.covered_by && !P.force) return 'error: element ' + P.pick + ' (' + e.role + ' "' + e.name + '") is under ' + e.covered_by + ' (add &force=1 to click there anyway)';
    return e.point[0] + ' ' + e.point[1] + '\t' + e.role + ' "' + e.name + '"' + (e.covered_by ? ' under ' + e.covered_by : '');
  }

  const list = [];
  for (let i = 0; i < found.length; i++) {
    const e = entry(i);
    if (e.offscreen && !P.all) continue;
    list.push(e);
  }
  const se = document.scrollingElement || document.documentElement;
  const head = {
    url: String(location.href),
    title: String(document.title || ''),
    viewport_css: [innerWidth, innerHeight],
    scroll_css: [Math.round(se.scrollLeft), Math.round(se.scrollTop)],
    page_css: [se.scrollWidth, se.scrollHeight],
    window_pixels_per_css_pixel: P.ps,
    count: found.length,
    shown: list.length,
  };
  if (P.json) return JSON.stringify(Object.assign(head, { elements: list }));
  const lines = [
    head.url + (head.title ? '  "' + cut(head.title, 80) + '"' : ''),
    'viewport ' + head.viewport_css.join('×') + ' css px, scrolled ' + head.scroll_css.join(',') + ' of ' + head.page_css.join('×') +
      '; ' + head.shown + ' of ' + head.count + ' controls shown' + (P.all ? '' : ' (the rest are out of view: ?all=1)') +
      '; points are window pixels, as /click?x=&y= takes them',
  ];
  for (const e of list) {
    let line = '[' + e.n + '] ' + e.role + ' "' + e.name + '"';
    if (e.value) line += ' = "' + e.value + '"';
    if (e.states) line += ' [' + e.states.join(',') + ']';
    if (e.point) line += ' @' + e.point.join(',');
    else line += ' (' + e.rect[0] + ',' + e.rect[1] + ' ' + e.rect[2] + '×' + e.rect[3] + ')';
    if (e.covered_by) line += ' under ' + e.covered_by;
    if (e.offscreen) line += ' offscreen';
    if (e.guessed) line += ' (guessed)';
    if (e.frame) line += ' in ' + e.frame;
    if (e.href) line += ' -> ' + cut(e.href, 100);
    lines.push(line);
  }
  return lines.join('\n') + '\n';
})
