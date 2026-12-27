// The memory map: nested circles on one Canvas 2D, from every memory down to a single one.
// The server owns the grouping and the counts. This file keeps only the groups near the view,
// so memory use depends on the screen and not on how many memories exist.
(function () {
  'use strict';
  const LIMIT = {open: 16, cached: 48, lines: 1500, request: 12};
  const RECHECK_MS = 60000;
  const clamp = (v, lo, hi) => Math.max(lo, Math.min(hi, v));
  const day = new Intl.DateTimeFormat(undefined, {day: 'numeric', month: 'short', year: 'numeric', timeZone: 'UTC'});
  const month = new Intl.DateTimeFormat(undefined, {month: 'short', year: 'numeric', timeZone: 'UTC'});
  const short = (text, n) => text.length > n ? text.slice(0, n - 1).trimEnd() + '…' : text;

  function labelText(label) {
    if (Array.isArray(label)) return label.map(name => short(name, 16)).join(' – ');
    if (label && typeof label === 'object') {
      const [from, to] = [label.from, label.to].map(value => new Date(value + 'T00:00:00Z'));
      if (!(from <= to)) return 'Undated';
      return (to - from > 45 * 86400000 ? month : day).formatRange(from, to);
    }
    return String(label || 'Memory');
  }

  // Tight, repeatable packing: connected circles first so their lines stay short, then by size, each
  // in the free spot nearest the centre. Circles of one size then swap places to read in the order
  // the server gave, by date or name. Depends only on the group's own children, so a reloaded group
  // lands exactly where it was.
  function pack(children, aspect) {
    const sizes = children.map(c => Math.pow(1.08, Math.round(Math.log(c.key === undefined ? 1 + 0.12 * Math.log2(1 + c.links) : 1.25 * Math.pow(c.count, 0.36)) / Math.log(1.08))));
    const largest = Math.max(...sizes);
    const items = children.map((c, i) => ({c, i, tied: c.links > 0, r: Math.max(sizes[i], largest / 6) * 1.07})).sort((a, b) => b.tied - a.tied || b.r - a.r || a.i - b.i);
    const placed = [];
    const far = (x, y) => Math.hypot(x / aspect, y);
    for (const item of items) {
      let best = placed.length ? null : {x: 0, y: 0, d: 0};
      const consider = (x, y) => {
        const d = far(x, y);
        if (best && d >= best.d - 1e-9) return;
        for (const p of placed) if (Math.hypot(p.x - x, p.y - y) < p.r + item.r - 1e-6) return;
        best = {x, y, d};
      };
      if (placed.length === 1) consider(placed[0].r + item.r, 0);
      for (let a = 0; a < placed.length; a++) for (let b = a + 1; b < placed.length; b++) {
        const A = placed[a], B = placed[b], ra = A.r + item.r, rb = B.r + item.r;
        const dx = B.x - A.x, dy = B.y - A.y, d = Math.hypot(dx, dy);
        if (d > ra + rb) continue;
        const along = (ra * ra - rb * rb + d * d) / (2 * d), off = Math.sqrt(Math.max(0, ra * ra - along * along));
        const x = A.x + along * dx / d, y = A.y + along * dy / d;
        consider(x - off * dy / d, y + off * dx / d);
        consider(x + off * dy / d, y - off * dx / d);
      }
      placed.push(Object.assign(item, {x: best.x, y: best.y}));
    }
    for (let i = 0, j; i < placed.length; i = j) {
      const {r, tied} = placed[i];
      for (j = i; j < placed.length && placed[j].r === r && placed[j].tied === tied;) j++;
      const row = p => Math.round(p.y / r / 1.2), spots = placed.slice(i, j).map(({x, y}) => ({x, y})).sort((a, b) => row(a) - row(b) || a.x - b.x);
      spots.forEach((at, n) => Object.assign(placed[i + n], at));
    }
    const mid = axis => (Math.min(...placed.map(p => p[axis] - p.r)) + Math.max(...placed.map(p => p[axis] + p.r))) / 2;
    const cx = placed.length ? mid('x') : 0, cy = placed.length ? mid('y') : 0;
    const reach = Math.max(1e-9, ...placed.map(p => Math.hypot(p.x - cx, p.y - cy) + p.r));
    for (const p of placed) Object.assign(p.c, {x: (p.x - cx) / reach * 0.94, y: (p.y - cy) / reach * 0.94, r: p.r / 1.07 / reach * 0.94});
  }

  window.createMap = function createMap(container, options) {
    const {request, color, css, onSelect, onView, onMessage} = options;
    const moveMs = ms => options.reducedMotion() ? 0 : ms;
    const canvas = document.createElement('canvas'), live = document.createElement('div');
    canvas.tabIndex = 0;
    canvas.setAttribute('role', 'application');
    canvas.setAttribute('aria-label', 'Memory map. Arrow keys move between circles, Enter opens one, Escape goes back out, plus and minus zoom, 0 shows everything.');
    live.className = 'map-live';
    live.setAttribute('aria-live', 'polite');
    container.append(canvas, live);
    const ctx = canvas.getContext('2d');
    // World units: the whole map is a circle of radius 1. Doubles keep the deepest level exact.
    const cam = {x: 0, y: 0, k: 1};
    const groups = new Map();
    let rev = null, totals = {memories: 0, links: 0}, newer = false, scope = '';
    let open = [], marks = [], titles = [], lines = 0, hidden = 0, focus = null;
    let W = 0, H = 0, aspect = 1.4, tick = 0, raf = 0, dead = false, flight = null, fitted = true, failed = false;
    let pending = null, failedAt = 0, selected = null, hover = null, cursor = null, checkedAt = 0;

    const idOf = child => child.key === undefined ? child.id : child.key;
    const X = x => (x - cam.x) * cam.k + W / 2, Y = y => (y - cam.y) * cam.k + H / 2;
    const side = () => Math.min(W, H);
    const openAt = () => Math.max(80, side() * 0.19);
    const onScreen = (c, pad = 0) => {
      const r = c.wr * cam.k + pad, x = X(c.wx), y = Y(c.wy);
      return x + r > 0 && x - r < W && y + r > 0 && y - r < H;
    };

    const naming = c => c.key === undefined ? options.name(c) : options.name({label: labelText(c.label)});

    // --- Groups: loaded near the view, dropped when far from it.
    function install(raw) {
      const parent = raw.parent === null ? null : groups.get(raw.parent);
      if (raw.parent !== null && !parent) return null;
      const self = parent && parent.children.get(raw.key);
      if (parent && !self) return null;
      const old = groups.get(raw.key);
      if (old) {
        // Same map version, same places. Only the live text can differ.
        for (const c of raw.children) {
          const known = old.children.get(idOf(c));
          if (known) Object.assign(known, {name: naming(c), wrapped: null});
        }
        old.used = ++tick;
        return old;
      }
      const group = {key: raw.key, parent, self, name: labelText(raw.label), count: raw.count, children: new Map(),
        links: raw.links, outside: raw.outside, born: performance.now(), used: ++tick,
        wx: self ? self.wx : 0, wy: self ? self.wy : 0, wr: self ? self.wr : 1};
      pack(raw.children, parent ? 1 : aspect);
      for (const c of raw.children) {
        c.name = naming(c);
        Object.assign(c, {group, wx: group.wx + c.x * group.wr, wy: group.wy + c.y * group.wr, wr: c.r * group.wr});
        group.children.set(idOf(c), c);
      }
      groups.set(raw.key, group);
      return group;
    }
    function evict(incoming) {
      if (groups.size <= LIMIT.cached) return;
      const using = new Set(open);
      for (const raw of incoming) using.add(groups.get(raw.key));
      const oldest = [...groups.values()].sort((a, b) => a.used - b.used);
      // Evicting the last child makes its parent eligible in the same frame.
      while (groups.size > LIMIT.cached) {
        const parents = new Set([...groups.values()].map(g => g.parent));
        const victim = oldest.find(g => groups.has(g.key) && !using.has(g) && !parents.has(g));
        if (!victim) break;
        groups.delete(victim.key);
      }
    }
    function abort() {
      if (pending) pending.control.abort();
      pending = null;
    }
    function clear() {
      abort();
      groups.clear();
      flight = selected = null;
      live.textContent = '';
      survey.open = [];
      rev = null; open = []; marks = []; titles = []; focus = hover = cursor = null;
      lines = hidden = 0;
    }
    // One request at a time. Gives null when a newer request replaced this one, and false after
    // the map itself had to be reloaded. A reply counts only if nothing replaced it and it belongs to this map version.
    async function load(params, keys = []) {
      abort();
      const mine = pending = {keys, control: new AbortController()};
      try {
        const reply = await request({scope, rev, ...params}, mine.control.signal);
        if (dead || pending !== mine) return null;
        pending = null;
        if (rev && reply.rev !== rev) return restart();
        rev = reply.rev; failed = false; checkedAt = Date.now();
        totals = {memories: reply.memories, links: reply.links};
        newer = reply.newer;
        for (const raw of reply.groups) install(raw);
        // Enforce the bound before returning, even between animation frames.
        evict(reply.groups);
        return reply;
      } catch (error) {
        if (dead || pending !== mine) return null;
        pending = null;
        if (error.code === 409) return restart();
        throw error;
      }
    }
    // Something shown is no longer current: drop everything, then rebuild around the same place.
    async function restart() {
      clear();
      options.onInvalidate();
      onMessage('Memories changed. Refreshing the map…');
      draw();
      await start(false);
      return false;
    }
    async function start(fresh) {
      try {
        if (!await load({})) return;
        onMessage(totals.memories ? null : 'No memories in this scope yet.');
        if (fresh || !groups.get(0).children.size) home(0);
        else if (![...groups.get(0).children.values()].some(c => onScreen(c))) home(0);
        schedule();
      } catch (error) { fail(error); }
    }
    function fail(error) {
      failed = true; failedAt = performance.now();
      onMessage(error.code === 404 ? 'This memory is not in the selected scope.' : 'Could not load the map: ' + error.message,
        error.code === 404 ? null : retry, groups.size > 0, error);
    }
    // Moving on dismisses a problem and tries again, at most once a second.
    function moveOn() {
      if (!failed || !groups.size || performance.now() - failedAt < 1000) return;
      failed = false;
      onMessage(null);
    }
    function retry() {
      failed = false;
      onMessage(null);
      if (groups.size) schedule(); else start(true);
    }

    // --- View: which circles are open, and what is still missing.
    function survey() {
      const root = groups.get(0);
      open = []; marks = [];
      const missing = [], was = new Set(survey.open || []);
      if (root) {
        const queue = [root];
        while (queue.length) {
          queue.sort((a, b) => b.wr - a.wr);
          const group = queue.shift();
          if (open.length >= LIMIT.open) { if (group.self) marks.push(group.self); continue; }
          open.push(group);
          group.used = ++tick;
          for (const child of group.children.values()) {
            child.open = false;
            if (child.key === undefined) { marks.push(child); continue; }
            const r = child.wr * cam.k, wanted = r > openAt() * (was.has(child.key) ? 0.82 : 1) && onScreen(child);
            const ready = wanted && groups.get(child.key);
            if (ready) { queue.push(ready); continue; }
            marks.push(child);
            if (wanted) missing.push(child);
          }
        }
        for (const group of open) if (group.self) group.self.open = true;
      }
      survey.open = open.map(g => g.key);
      focus = root || null;
      for (const group of open) {
        if (Math.hypot(X(group.wx) - W / 2, Y(group.wy) - H / 2) < group.wr * cam.k && group.wr * cam.k > side() * 0.3 && group.wr < focus.wr) focus = group;
      }
      return missing;
    }
    function fetchMissing(missing) {
      if (failed || !rev) return;
      const keys = missing.sort((a, b) => b.wr - a.wr).slice(0, LIMIT.request).map(c => c.key);
      if (pending) {
        if (!pending.keys.length || pending.keys.some(k => keys.includes(k))) return;
        abort();
      }
      if (keys.length) load({group: keys.join(',')}, keys).then(schedule, fail);
    }

    // --- Camera.
    function bounds() {
      const root = groups.get(0), box = [Infinity, Infinity, -Infinity, -Infinity];
      for (const c of root ? root.children.values() : []) {
        box[0] = Math.min(box[0], c.wx - c.wr); box[1] = Math.min(box[1], c.wy - c.wr);
        box[2] = Math.max(box[2], c.wx + c.wr); box[3] = Math.max(box[3], c.wy + c.wr);
      }
      return box[0] < Infinity ? box : [-1, -1, 1, 1];
    }
    function homeView() {
      const [l, t, r, b] = bounds(), top = 62, edge = 22, bottom = 58;
      const k = Math.min((W - 2 * edge) / (r - l), (H - top - bottom) / (b - t));
      return {x: (l + r) / 2, y: (t + b) / 2 + (bottom - top) / 2 / k, k};
    }
    function limits(k) {
      const smallest = focus ? Math.min(...[...focus.children.values()].map(c => c.wr)) : 1;
      return clamp(k, homeView().k * 0.8, Math.max(homeView().k, side() * 0.42 / smallest));
    }
    function fly(to, ms = 650) {
      ms = moveMs(ms);
      fitted = false; moveOn();
      if (!ms) { flight = null; Object.assign(cam, to); return schedule(); }
      flight = {from: {...cam}, to, at: performance.now(), ms};
      schedule();
    }
    function step(now) {
      if (!flight) return;
      const {from, to, at, ms} = flight, t = clamp((now - at) / ms, 0, 1), e = t < 0.5 ? 4 * t * t * t : 1 - Math.pow(-2 * t + 2, 3) / 2;
      if (t >= 1) { Object.assign(cam, to); flight = null; return; }
      cam.k = from.k * Math.pow(to.k / from.k, e);
      // Move with the zoom, so the target glides instead of rushing across the screen.
      const same = Math.abs(Math.log(to.k / from.k)) < 1e-3;
      const s = same ? e : (1 / from.k - 1 / cam.k) / (1 / from.k - 1 / to.k);
      cam.x = from.x + (to.x - from.x) * s; cam.y = from.y + (to.y - from.y) * s;
    }
    function home(ms) { fly(homeView(), ms); fitted = true; }
    // Centred in the part of the map that no list covers.
    const circleView = (c, share) => {
      const covered = options.covered(), k = Math.min(H, W - covered) * share / c.wr;
      return {x: c.wx - covered / 2 / k, y: c.wy, k};
    };
    function enter(child) {
      if (child.key !== undefined) return fly(circleView(child, 0.45));
      select(child);
    }
    function out() {
      if (!focus || !focus.parent) return home();
      const parent = focus.parent;
      parent.parent ? fly(circleView(parent, 0.45)) : home();
    }
    function zoomAt(factor, x = W / 2, y = H / 2) {
      flight = null; fitted = false; moveOn();
      const k = limits(cam.k * factor), wx = cam.x + (x - W / 2) / cam.k, wy = cam.y + (y - H / 2) / cam.k;
      cam.x = wx - (x - W / 2) / k; cam.y = wy - (y - H / 2) / k; cam.k = k;
      hold();
      schedule();
    }
    function pan(dx, dy) {
      flight = null; fitted = false; moveOn();
      cam.x -= dx / cam.k; cam.y -= dy / cam.k;
      hold();
      schedule();
    }
    // The map can never be pushed fully off the screen.
    function hold() {
      const [l, t, r, b] = bounds();
      cam.x = clamp(cam.x, l, r); cam.y = clamp(cam.y, t, b);
    }
    function select(child) {
      selected = child ? {id: child.id} : null;
      if (child && child.wr * cam.k < 34) fly(circleView(child, 0.14));
      onSelect(child ? child.id : null);
      schedule();
    }

    // --- Drawing.
    function schedule() { if (!raf && !dead) raf = requestAnimationFrame(frame); }
    function frame(now) {
      raf = 0;
      step(now);
      const missing = survey();
      draw();
      fetchMissing(missing);
      if (flight || open.some(g => performance.now() - g.born < 260)) schedule();
    }
    function wrap(child, text, font, width, rows) {
      const slot = font + Math.round(width / 6) + '/' + rows;
      if (child.wrapped && child.wrapped.slot === slot) return child.wrapped.lines;
      ctx.font = font;
      const result = [], fits = s => ctx.measureText(s).width <= width;
      let line = '';
      const cut = s => { while (s.length > 1 && !fits(s + '…')) s = s.slice(0, -1); return s.trimEnd() + '…'; };
      const words = text.split(' ');
      for (let i = 0; i < words.length; i++) {
        const next = line ? line + ' ' + words[i] : words[i];
        if (fits(next)) { line = next; continue; }
        if (result.length === rows - 1 || !line) { line = cut(line ? next : words[i]); break; }
        result.push(line); line = '';
        i--;
      }
      result.push(line);
      child.wrapped = {slot, lines: result};
      return result;
    }
    const mix = (hex, alpha) => {
      const n = parseInt(hex.slice(1), 16);
      return `rgba(${n >> 16},${n >> 8 & 255},${n & 255},${alpha})`;
    };
    function circle(x, y, r) { ctx.beginPath(); ctx.arc(x, y, r, 0, 2 * Math.PI); }
    function pill(text, x, y, strong) {
      ctx.font = `${strong ? 600 : 500} 12.5px system-ui, sans-serif`;
      const full = short(text, strong ? 40 : 90), w = Math.min(W - 16, ctx.measureText(full).width + 18), h = 24;
      const box = {x: clamp(x - w / 2, 8, Math.max(8, W - w - 8)), y: clamp(y - h / 2, 8, H - h - 8), w, h};
      return {...box, full, strong, draw() {
        ctx.font = `${strong ? 600 : 500} 12.5px system-ui, sans-serif`;
        ctx.beginPath(); ctx.roundRect(box.x, box.y, w, h, 12);
        ctx.fillStyle = css('--surface'); ctx.fill();
        ctx.strokeStyle = css('--line-strong'); ctx.lineWidth = 1; ctx.stroke();
        ctx.fillStyle = css('--text'); ctx.textAlign = 'center'; ctx.textBaseline = 'middle';
        ctx.fillText(full, box.x + w / 2, box.y + h / 2 + 0.5, w - 12);
      }};
    }
    // Every link belongs to exactly one line, or lies inside one closed circle.
    function linksInView() {
      const list = [];
      let counted = 0;
      for (const group of open) {
        for (const [a, b, n] of group.links) {
          const A = group.children.get(a), B = group.children.get(b);
          if (A && B && A.open === B.open) list.push({A, B, n, near: group.wr});
        }
        for (const [a, b, n] of group.outside) {
          const A = group.children.get(a);
          let up = group.parent, B;
          while (up && !(B = up.children.get(b))) up = up.parent;
          if (A && B && !A.open && !B.open) list.push({A, B, n, near: group.wr});
        }
      }
      const mine = l => selected && (l.A.id === selected.id || l.B.id === selected.id) ? 1 : 0;
      list.sort((p, q) => mine(q) - mine(p) || q.n - p.n);
      list.length = Math.min(list.length, LIMIT.lines);
      for (const l of list) { counted += l.n; l.mine = mine(l); }
      let inside = 0;
      for (const mark of marks) inside += mark.inside;
      hidden = Math.max(0, totals.links - inside - counted);
      lines = list.length;
      return list;
    }
    function draw() {
      if (W < 2 || H < 2) return;
      ctx.clearRect(0, 0, W, H);
      const now = performance.now(), still = moveMs(1) === 0;
      const age = group => still ? 1 : clamp((now - group.born) / 240, 0, 1);
      for (const group of open) {
        if (!group.self) continue;
        const tint = color(group.self.type);
        circle(X(group.wx), Y(group.wy), group.wr * cam.k);
        ctx.fillStyle = mix(tint, 0.045); ctx.fill();
        ctx.strokeStyle = mix(tint, 0.4); ctx.lineWidth = 1.25; ctx.stroke();
      }
      ctx.lineCap = 'round';
      const edge = css('--muted'), hot = css('--coral'), list = linksInView(), top = Math.log2(1 + list.reduce((m, l) => Math.max(m, l.n), 1));
      // Lines of the circle in focus lead; the rest stay as faint context.
      const near = c => { for (let g = c.group; g; g = g.parent) if (g === focus) return true; return false; };
      for (const {A, B, n, mine} of list.reverse()) {
        const ax = X(A.wx), ay = Y(A.wy), bx = X(B.wx), by = Y(B.wy), d = Math.hypot(bx - ax, by - ay);
        const ra = A.wr * cam.k, rb = B.wr * cam.k;
        if (d <= ra + rb || Math.max(ax, bx) < 0 || Math.min(ax, bx) > W || Math.max(ay, by) < 0 || Math.min(ay, by) > H) continue;
        const ux = (bx - ax) / d, uy = (by - ay) / d, weight = Math.log2(1 + n) / top;
        ctx.globalAlpha = Math.min(age(A.group), age(B.group)) * (mine ? 0.95 : (0.14 + weight * 0.3) * (selected ? 0.4 : 1) * (near(A) || near(B) ? 1 : 0.3));
        ctx.strokeStyle = mine ? hot : edge;
        ctx.lineWidth = mine ? 2 : 0.8 + weight * 2.4;
        ctx.beginPath(); ctx.moveTo(ax + ux * ra, ay + uy * ra); ctx.lineTo(bx - ux * rb, by - uy * rb); ctx.stroke();
      }
      ctx.textAlign = 'center'; ctx.textBaseline = 'middle';
      for (const c of marks) {
        if (!onScreen(c, 4)) continue;
        const x = X(c.wx), y = Y(c.wy), r = c.wr * cam.k, tint = color(c.type), leaf = c.key === undefined;
        ctx.globalAlpha = age(c.group);
        circle(x, y, Math.max(r, 1.5));
        ctx.fillStyle = css('--bg'); ctx.fill();
        // Small memories are solid dots; as they grow they open up to hold their text.
        const solid = leaf ? clamp((34 - r) / 14, 0, 1) : 0;
        ctx.fillStyle = mix(tint, leaf ? 0.14 + 0.76 * solid : 0.2); ctx.fill();
        const picked = selected && leaf && c.id === selected.id;
        ctx.strokeStyle = picked ? hot : c === hover || c === cursor ? css('--text') : mix(tint, 0.85);
        ctx.lineWidth = picked ? 3 : c === hover || c === cursor ? 2 : leaf ? 1 : 1.5;
        ctx.stroke();
        c.told = false;
        ctx.fillStyle = css('--text');
        if (leaf && r >= 32) {
          const size = clamp(r / 7, 11, 19), rows = Math.max(1, Math.floor(r * 1.25 / (size * 1.32)));
          const text = wrap(c, c.name, `500 ${size.toFixed(1)}px system-ui, sans-serif`, r * 1.6, rows);
          ctx.font = `500 ${size.toFixed(1)}px system-ui, sans-serif`;
          text.forEach((line, i) => ctx.fillText(line, x, y + (i - (text.length - 1) / 2) * size * 1.32));
          c.told = !text.at(-1).endsWith('…');
        } else if (!leaf && r >= 17) {
          const size = clamp(r / 4.6, 9.5, 21), rows = clamp(Math.floor((r * 1.35 - (r > 27 ? 12 : 0)) / (size * 1.2)), 1, 3), font = `650 ${size.toFixed(1)}px system-ui, sans-serif`;
          const text = wrap(c, c.name, font, r * 1.68, rows), small = Math.max(10, size * 0.72), total = r > 27;
          const top = y - ((text.length - 1) * size * 1.2 + (total ? small * 1.3 : 0)) / 2;
          ctx.font = font;
          text.forEach((line, i) => ctx.fillText(line, x, top + i * size * 1.2));
          if (total) {
            ctx.font = `500 ${small.toFixed(1)}px system-ui, sans-serif`;
            ctx.fillStyle = css('--text-secondary');
            ctx.fillText(c.count.toLocaleString(), x, top + (text.length - 1) * size * 1.2 + size * 0.6 + small * 0.75);
          }
          c.told = !text.at(-1).endsWith('…');
        }
      }
      ctx.globalAlpha = 1;
      // Names of open circles sit on their upper rim; bigger circles win the space.
      titles = [];
      for (const group of open) {
        if (!group.self || Y(group.wy - group.wr) < -20) continue;
        const box = pill(group.name, X(group.wx), Y(group.wy - group.wr), true);
        if (box.w > group.wr * cam.k * 2 || titles.some(t => box.x < t.x + t.w && box.x + box.w > t.x && box.y < t.y + t.h && box.y + box.h > t.y)) continue;
        titles.push(Object.assign(box, {child: group.self}));
        box.draw();
      }
      const hint = hover || cursor;
      if (hint && !hint.told && !hint.open && !(selected && hint.id === selected.id)) pill(hint.key === undefined ? hint.name : `${hint.name} · ${hint.count.toLocaleString()}`, X(hint.wx), Y(hint.wy) - Math.max(6, hint.wr * cam.k) - 18, false).draw();
      const trail = [];
      for (let g = focus; g; g = g.parent) trail.unshift({key: g.key, name: g.name});
      onView({...totals, hidden, newer, trail, loading: Boolean(pending), here: focus ? [...focus.children.values()] : []});
    }

    // --- Input.
    const pointers = new Map();
    let moved = 0, pinch = 0, tapped = {at: 0, x: 0, y: 0};
    const spot = event => { const box = canvas.getBoundingClientRect(); return {x: event.clientX - box.left, y: event.clientY - box.top}; };
    function hit(x, y, slop) {
      const title = titles.find(t => x >= t.x && x <= t.x + t.w && y >= t.y && y <= t.y + t.h);
      if (title) return title.child;
      let best = null, close = Infinity;
      for (const c of marks) {
        const d = Math.hypot(X(c.wx) - x, Y(c.wy) - y) - c.wr * cam.k;
        if (d < slop && d < close) { best = c; close = d; }
      }
      return best;
    }
    function settle() {
      const [a, b] = [...pointers.values()];
      pinch = b ? Math.hypot(a.x - b.x, a.y - b.y) : 0;
    }
    canvas.addEventListener('pointerdown', event => {
      if (event.button) return;
      canvas.setPointerCapture(event.pointerId);
      if (!pointers.size) moved = 0;
      pointers.set(event.pointerId, spot(event));
      if (pointers.size > 1) moved = 99;
      flight = null; cursor = null;
      settle();
    });
    canvas.addEventListener('pointermove', event => {
      const at = spot(event), last = pointers.get(event.pointerId);
      if (!last) {
        const next = event.pointerType === 'touch' ? null : hit(at.x, at.y, 3);
        canvas.style.cursor = next ? 'pointer' : 'grab';
        if (next !== hover) { hover = next; schedule(); }
        return;
      }
      const before = [...pointers.values()];
      pointers.set(event.pointerId, at);
      const after = [...pointers.values()], middle = list => list.slice(0, 2).reduce((m, p) => ({x: m.x + p.x / Math.min(2, list.length), y: m.y + p.y / Math.min(2, list.length)}), {x: 0, y: 0});
      const m0 = middle(before), m1 = middle(after);
      moved += Math.hypot(m1.x - m0.x, m1.y - m0.y);
      if (moved < 5) return;
      hover = null;
      canvas.style.cursor = 'grabbing';
      pan(m1.x - m0.x, m1.y - m0.y);
      if (after.length > 1) {
        const wide = Math.hypot(after[0].x - after[1].x, after[0].y - after[1].y);
        if (pinch > 0 && wide > 0) zoomAt(wide / pinch, m1.x, m1.y);
        pinch = wide;
      }
    });
    function release(event) {
      if (!pointers.delete(event.pointerId)) return;
      settle();
      canvas.style.cursor = 'grab';
      if (event.type !== 'pointerup' || pointers.size || moved >= 5) return;
      const at = spot(event), found = hit(at.x, at.y, event.pointerType === 'touch' ? 14 : 4), now = performance.now();
      const twice = now - tapped.at < 320 && Math.hypot(at.x - tapped.x, at.y - tapped.y) < 24;
      tapped = {at: now, ...at};
      if (found) enter(found);
      else if (twice) fly({k: limits(cam.k * 2.2), x: cam.x + (at.x - W / 2) / cam.k * 0.55, y: cam.y + (at.y - H / 2) / cam.k * 0.55}, 320);
      else if (selected) select(null);
    }
    canvas.addEventListener('pointerup', release);
    canvas.addEventListener('pointercancel', release);
    canvas.addEventListener('pointerleave', () => { if (hover) { hover = null; schedule(); } });
    canvas.addEventListener('wheel', event => {
      event.preventDefault();
      const at = spot(event), unit = event.deltaMode === 1 ? 24 : event.deltaMode === 2 ? 300 : 1;
      zoomAt(Math.exp(-clamp(event.deltaY * unit, -240, 240) * (event.ctrlKey ? 0.01 : 0.0022)), at.x, at.y);
    }, {passive: false});
    function walk(dx, dy) {
      const from = cursor && marks.includes(cursor) ? cursor : null;
      const x = from ? X(from.wx) : W / 2, y = from ? Y(from.wy) : H / 2;
      let best = null, score = Infinity;
      for (const c of marks) {
        const cx = X(c.wx), cy = Y(c.wy), ox = cx - x, oy = cy - y;
        if (c === from || cx < 0 || cx > W || cy < 0 || cy > H || c.wr * cam.k < 3) continue;
        const along = ox * dx + oy * dy, across = Math.abs(ox * dy) + Math.abs(oy * dx);
        if (from && along <= across * 0.5) continue;
        const s = from ? along + across * 2 : Math.hypot(ox, oy);
        if (s < score) { best = c; score = s; }
      }
      if (!best) return;
      cursor = best;
      live.textContent = best.key === undefined ? best.name : `${best.name}, ${best.count.toLocaleString()} memories`;
      schedule();
    }
    canvas.addEventListener('keydown', event => {
      if (event.ctrlKey || event.metaKey || event.altKey) return;
      const move = {ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1]}[event.key];
      if (move) walk(...move);
      else if (event.key === 'Enter' || event.key === ' ') cursor && marks.includes(cursor) ? enter(cursor) : walk(0, 0);
      else if (event.key === '+' || event.key === '=') zoomAt(1.5);
      else if (event.key === '-') zoomAt(1 / 1.5);
      else if (event.key === '0' || event.key === 'Home') home();
      else if (event.key === 'Escape' && !selected) out();
      else return;
      event.preventDefault();
      if (event.key !== 'Escape') event.stopPropagation();
    });
    canvas.addEventListener('blur', () => { if (cursor) { cursor = null; schedule(); } });

    function resize() {
      const w = container.clientWidth, h = container.clientHeight, ratio = Math.min(2, window.devicePixelRatio || 1);
      if (w < 2 || h < 2) return;
      const first = W < 2;
      W = w; H = h;
      canvas.width = Math.round(w * ratio); canvas.height = Math.round(h * ratio);
      ctx.setTransform(ratio, 0, 0, ratio, 0, 0);
      if (groups.size && (fitted || first)) Object.assign(cam, homeView());
      schedule();
    }
    const resizer = new ResizeObserver(resize);
    resizer.observe(container);
    // An idle map must not keep showing something that was forgotten meanwhile.
    function recheck() {
      if (dead || document.hidden || !rev || pending || flight || pointers.size || Date.now() - checkedAt < RECHECK_MS * 0.9) return;
      load({group: '0'}).then(schedule, () => {});
    }
    const timer = setInterval(recheck, RECHECK_MS / 6);
    document.addEventListener('visibilitychange', recheck);
    resize();

    return {
      show(nextScope) { scope = nextScope; clear(); selected = null; fitted = true; aspect = clamp(W / Math.max(1, H), 0.6, 1.9); onMessage('Loading memories…'); draw(); return start(true); },
      reload() { clear(); options.onInvalidate(); draw(); return start(false); },
      async goTo(id) {
        flight = null;
        try {
          const reply = await load({at: id});
          if (reply === null || reply === false && !await load({at: id})) return;
          onMessage(null);
          for (const group of groups.values()) {
            const leaf = group.children.get(id);
            if (!leaf || leaf.key !== undefined) continue;
            selected = {id};
            fly(circleView(leaf, 0.14), 900);
            onSelect(id);
            return;
          }
          throw Object.assign(new Error('Memory not found'), {code: 404});
        } catch (error) {
          if (!groups.size) await start(true);
          if (groups.size || error.code !== 404) fail(error);
        }
      },
      enter, home, out, zoom: factor => { zoomAt(factor); },
      open(key) { const g = groups.get(key); if (g) g.parent ? fly(circleView(g, 0.45)) : home(); },
      deselect() { selected = null; schedule(); },
      refresh: schedule,
      focus: () => canvas.focus({preventScroll: true}),
      stats: () => ({groups: groups.size, open: open.length, marks: marks.length, lines, hidden, rev, cam: {...cam},
        focus: focus && focus.name, pending: Boolean(pending), flying: Boolean(flight),
        at: marks.concat(open.map(g => g.self).filter(Boolean)).map(c => ({id: idOf(c), name: c.name, open: c.open, x: X(c.wx), y: Y(c.wy), r: c.wr * cam.k}))}),
      destroy() {
        dead = true;
        clear();
        clearInterval(timer);
        document.removeEventListener('visibilitychange', recheck);
        if (raf) cancelAnimationFrame(raf);
        resizer.disconnect();
        canvas.remove(); live.remove();
      }
    };
  };
})();
