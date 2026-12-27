// The memory map: one 3D volume on Canvas 2D, from every memory down to a single one.
// Clusters nest inside clusters. One opens into its contents as the camera comes near and closes
// again behind it. The server owns the grouping and the counts. This file keeps only the groups
// near the view, so memory use depends on the screen and not on how many memories exist.
(function () {
  'use strict';
  const LIMIT = {open: 16, cached: 48, marks: 1000, lines: 1500, request: 12};
  const FOV = 50 * Math.PI / 180, PITCH = 1.35, POSE = {yaw: 0.3, pitch: 0.24};
  // Drawn sphere as a share of the space an item owns. The rest is room for links and depth.
  const LEAF = 0.34, CLUSTER = 0.42;
  const RECHECK_MS = 60000, APPEAR_MS = 420;
  const clamp = (v, lo, hi) => Math.max(lo, Math.min(hi, v));
  const day = new Intl.DateTimeFormat(undefined, {day: 'numeric', month: 'short', year: 'numeric', timeZone: 'UTC'});
  const month = new Intl.DateTimeFormat(undefined, {month: 'short', year: 'numeric', timeZone: 'UTC'});
  const short = (text, n) => text.length > n ? text.slice(0, n - 1).trimEnd() + '…' : text;
  const rgb = hex => [1, 3, 5].map(i => parseInt(hex.slice(i, i + 2), 16));
  const mix = (a, b, t) => a.map((v, i) => v + (b[i] - v) * t);
  const rgba = (c, a = 1) => `rgba(${c[0] | 0},${c[1] | 0},${c[2] | 0},${a})`;
  function hash(text) {
    let h = 2166136261;
    for (let i = 0; i < text.length; i++) h = Math.imul(h ^ text.charCodeAt(i), 16777619);
    return h >>> 0;
  }

  function labelText(label) {
    if (Array.isArray(label)) return label.map(name => short(name, 16)).join(' – ');
    if (label && typeof label === 'object') {
      const [from, to] = [label.from, label.to].map(value => new Date(value + 'T00:00:00Z'));
      if (!(from <= to)) return 'Undated';
      return (to - from > 45 * 86400000 ? month : day).formatRange(from, to);
    }
    return String(label || 'Memory');
  }

  // Repeatable places inside a unit ball. Items start spread through its whole volume, best connected
  // at the heart; connected items then pull together, and none may enter another's space. It depends
  // only on the group itself, so a reloaded group lands exactly where it was.
  function arrange(children, links, seed, stretch) {
    const n = children.length, at = new Map(children.map((c, i) => [c.key === undefined ? c.id : c.key, i]));
    const size = children.map(c => c.key === undefined ? 1 + 0.12 * Math.log2(1 + c.links) : 1.25 * Math.pow(c.count, 0.34));
    const least = Math.max(...size) / 6, degree = new Float64Array(n);
    const r = size.map(s => Math.max(s, least));
    const pairs = [];
    for (const [a, b, many] of links) {
      const i = at.get(a), j = at.get(b);
      if (i === undefined || j === undefined || i === j) continue;
      degree[i] += many; degree[j] += many;
      pairs.push([i, j, 0.012 * Math.min(4, 1 + Math.log2(many))]);
    }
    const order = children.map((_, i) => i).sort((a, b) => degree[b] - degree[a] || r[b] - r[a] || a - b);
    const reach = 1.25 * Math.cbrt(r.reduce((sum, v) => sum + v * v * v, 0));
    const P = Array.from({length: n}, () => [0, 0, 0]), turn = seed % 6283 / 1000, lean = (seed >>> 13) % 3141 / 1000;
    order.forEach((i, k) => {
      const out = n === 1 ? 0 : reach * Math.cbrt((k + 0.3) / n), h = 1 - 2 * ((k * 0.6180339887 + 0.5) % 1);
      const ring = Math.sqrt(1 - h * h), a = k * 2.399963 + turn, x = ring * Math.cos(a), z = ring * Math.sin(a);
      P[i] = [out * x * stretch[0], out * (h * Math.cos(lean) - z * Math.sin(lean)) * stretch[1], out * (h * Math.sin(lean) + z * Math.cos(lean)) * stretch[2]];
    });
    const pull = pairs.length ? 1 / Math.max(1, pairs.length / n) : 0;
    for (let round = 0; round < 90; round++) {
      const calm = 1 - round / 90;
      for (const [i, j, force] of pairs) for (let d = 0; d < 3; d++) {
        const move = (P[j][d] - P[i][d]) * force * pull * calm;
        P[i][d] += move * r[j] / (r[i] + r[j]); P[j][d] -= move * r[i] / (r[i] + r[j]);
      }
      for (let i = 0; i < n; i++) for (let d = 0; d < 3; d++) P[i][d] *= 1 - 0.012 * calm / stretch[d];
      for (let i = 0; i < n; i++) for (let j = i + 1; j < n; j++) {
        const dx = P[j][0] - P[i][0], dy = P[j][1] - P[i][1], dz = P[j][2] - P[i][2], want = r[i] + r[j];
        const have = Math.hypot(dx, dy, dz) || 1e-9;
        if (have >= want) continue;
        const push = (want - have) / have / want;
        for (const [d, v] of [[0, dx], [1, dy], [2, dz]]) { P[i][d] -= v * push * r[j]; P[j][d] += v * push * r[i]; }
      }
    }
    const mid = [0, 1, 2].map(d => (Math.min(...P.map((p, i) => p[d] - r[i])) + Math.max(...P.map((p, i) => p[d] + r[i]))) / 2);
    const full = Math.max(1e-9, ...P.map((p, i) => Math.hypot(p[0] - mid[0], p[1] - mid[1], p[2] - mid[2]) + r[i]));
    return P.map((p, i) => ({x: (p[0] - mid[0]) / full, y: (p[1] - mid[1]) / full, z: (p[2] - mid[2]) / full, r: r[i] / full}));
  }

  window.createMap = function createMap(container, options) {
    const {request, color, css, onSelect, onView, onMessage} = options;
    const still = () => options.reducedMotion();
    const canvas = document.createElement('canvas'), live = document.createElement('div');
    const HELP = {
      orbit: '3D memory map. Arrow keys move between memories and clusters, Enter opens one, Escape goes back out, Shift with arrows turns the map, plus and minus zoom, 0 shows everything.',
      fly: 'Flying through memories. Drag to look around, scroll or use W, A, S and D to move. Escape returns to orbit.'
    };
    canvas.tabIndex = 0;
    canvas.setAttribute('role', 'application');
    canvas.setAttribute('aria-roledescription', '3D memory map');
    canvas.setAttribute('aria-label', HELP.orbit);
    live.className = 'map-live';
    live.setAttribute('aria-live', 'polite');
    container.append(canvas, live);
    const ctx = canvas.getContext('2d');
    // The whole map is a ball of radius 1. The camera looks at a point from distance `d`; the eye
    // follows from both. Doubles, always used relative to the camera, keep the deepest level steady.
    const cam = {x: 0, y: 0, z: 0, d: 3, ...POSE};
    let right = [1, 0, 0], up = [0, 1, 0], back = [0, 0, 1], f = 1, shift = 0;
    const groups = new Map(), sprites = new Map(), widths = new Map(), keys = new Set();
    let rev = null, totals = {memories: 0, links: 0}, newer = false, scope = '';
    let open = [], marks = [], placed = [], lines = 0, hidden = 0, focus = null, local = 1;
    let W = 0, H = 0, tick = 0, raf = 0, dead = false, trip = null, fitted = true, failed = false, unsure = false;
    let pending = null, failedAt = 0, selected = null, hover = null, cursor = null, checkedAt = 0;
    let flying = false, spin = 0, tilt = 0, stepped = 0, theme = null;

    const idOf = child => child.key === undefined ? child.id : child.key;
    const naming = c => c.key === undefined ? options.name(c) : options.name({label: labelText(c.label)});
    const side = () => Math.min(W, H);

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
          if (known) known.name = naming(c);
        }
        old.used = ++tick;
        return old;
      }
      const group = {key: raw.key, parent, self, name: labelText(raw.label), count: raw.count, children: new Map(),
        links: raw.links, outside: raw.outside, shown: 0, used: ++tick,
        wx: self ? self.wx : 0, wy: self ? self.wy : 0, wz: self ? self.wz : 0, wr: self ? self.wr : 1};
      // The whole map is wider than deep. A wide window looks at its broad side;
      // a phone looks along it from above, so the length runs up the screen.
      const stretch = parent ? [1, 1, 1] : [1.27, 0.79, 0.85];
      const places = arrange(raw.children, raw.links, hash(JSON.stringify(raw.label) + (self ? self.type : '')), stretch);
      raw.children.forEach((c, i) => {
        const {x, y, z, r} = places[i];
        Object.assign(c, {group, name: naming(c), wx: group.wx + x * group.wr, wy: group.wy + y * group.wr, wz: group.wz + z * group.wr, wr: r * group.wr,
          tint: color(c.type), s: {}, open: false});
        group.children.set(idOf(c), c);
      });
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
      trip = selected = null; spin = tilt = 0;
      live.textContent = '';
      rev = null; open = []; marks = []; focus = hover = cursor = null;
      lines = hidden = 0; placed = [];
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
        if (fresh || !groups.get(0).children.size) home(0); else unsure = true;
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

    // --- Camera.
    function aim() {
      const cy = Math.cos(cam.yaw), sy = Math.sin(cam.yaw), cp = Math.cos(cam.pitch), sp = Math.sin(cam.pitch);
      right = [cy, 0, -sy]; up = [-sy * sp, cp, -cy * sp]; back = [sy * cp, sp, cy * cp];
    }
    const eye = () => ({x: cam.x + back[0] * cam.d, y: cam.y + back[1] * cam.d, z: cam.z + back[2] * cam.d});
    const middle = () => W / 2 + shift;
    function project(c) {
      const x = c.wx - cam.x, y = c.wy - cam.y, z = c.wz - cam.z, s = c.s;
      s.a = x * right[0] + y * right[1] + z * right[2];
      s.b = x * up[0] + y * up[1] + z * up[2];
      s.depth = cam.d - (x * back[0] + y * back[1] + z * back[2]);
      s.away = Math.hypot(s.a, s.b, s.depth);
      // How large the item's own space looks. Inside it there is no limit.
      s.R = s.away <= c.wr ? Infinity : f * c.wr / s.away;
      s.ok = s.depth > near();
      s.x = middle() + f * s.a / s.depth; s.y = H / 2 - f * s.b / s.depth;
      return s;
    }
    // Things closer than this are not drawn. It follows the scale of what is around the camera.
    const near = () => Math.min(cam.d, local) * 0.04;
    const inView = c => c.s.R === Infinity || c.s.depth > 0 && c.s.x + c.s.R > 0 && c.s.x - c.s.R < W && c.s.y + c.s.R > 0 && c.s.y - c.s.R < H;
    // The part of the map that no list covers.
    const room = () => Math.max(120, Math.min(H, W - options.covered()));
    const facing = (c, share) => ({x: c.wx, y: c.wy, z: c.wz, d: f * c.wr / (room() * share)});
    const toCluster = c => facing(c, 0.4), toMemory = c => facing(c, 0.15);
    function homeView() {
      const root = groups.get(0), was = {yaw: cam.yaw, pitch: cam.pitch};
      const pose = W < H ? {yaw: POSE.yaw + Math.PI / 2, pitch: 0.95} : POSE;
      Object.assign(cam, pose); aim();
      const items = root ? [...root.children.values()].map(c => ({r: c.wr * 0.9,
        a: c.wx * right[0] + c.wy * right[1] + c.wz * right[2], b: c.wx * up[0] + c.wy * up[1] + c.wz * up[2], c: c.wx * back[0] + c.wy * back[1] + c.wz * back[2]})) : [];
      const span = k => items.length ? (Math.min(...items.map(i => i[k] - i.r)) + Math.max(...items.map(i => i[k] + i.r))) / 2 : 0;
      const a = span('a'), b = span('b'), small = W < 560;
      const hx = Math.max(60, (W - options.covered()) / 2 - (small ? 14 : 56)), hy = Math.max(60, H / 2 - (small ? 96 : 54));
      let d = 0.2;
      for (const i of items) d = Math.max(d, i.c + f * (Math.abs(i.a - a) + i.r) / hx, i.c + f * (Math.abs(i.b - b) + i.r) / hy);
      const at = {x: right[0] * a + up[0] * b, y: right[1] * a + up[1] * b, z: right[2] * a + up[2] * b, d: items.length ? d : 3, ...pose};
      Object.assign(cam, was); aim();
      return at;
    }
    // A trip rises far enough to see both ends, then comes down. It moves in step with the height,
    // so the ground passes at a calm speed at every scale.
    function travelTo(to, ms = 700) {
      moveOn();
      fitted = false; spin = tilt = 0; keys.clear();
      if (still()) { trip = null; Object.assign(cam, to); aim(); return schedule(); }
      const from = {...cam}, gap = Math.hypot(to.x - from.x, to.y - from.y, to.z - from.z), a = Math.log(from.d), b = Math.log(to.d);
      const rise = Math.max(0, Math.log(Math.max(gap, 1e-12)) - Math.max(a, b)), height = t => Math.exp(a + (b - a) * t + rise * 4 * t * (1 - t));
      const path = [0];
      for (let i = 1; i <= 64; i++) path.push(path[i - 1] + height((i - 0.5) / 64));
      const turn = to.yaw === undefined ? 0 : Math.atan2(Math.sin(to.yaw - from.yaw), Math.cos(to.yaw - from.yaw));
      trip = {from, to, turn, height, path, at: performance.now(), ms: Math.min(1700, ms + 130 * (rise + Math.abs(b - a)))};
      schedule();
    }
    function advance(now) {
      if (!trip) return;
      const {from, to, turn, height, path, at, ms} = trip, t = clamp((now - at) / ms, 0, 1), e = t < 0.5 ? 4 * t * t * t : 1 - Math.pow(-2 * t + 2, 3) / 2;
      if (t >= 1) { Object.assign(cam, to); trip = null; return aim(); }
      const i = Math.min(63, Math.floor(e * 64)), s = (path[i] + (path[i + 1] - path[i]) * (e * 64 - i)) / path[64];
      for (const k of ['x', 'y', 'z']) cam[k] = from[k] + (to[k] - from[k]) * s;
      cam.d = height(e);
      cam.yaw = from.yaw + turn * e;
      if (to.pitch !== undefined) cam.pitch = from.pitch + (to.pitch - from.pitch) * e;
      aim();
    }
    function home(ms) { setFlight(false); travelTo(homeView(), ms); fitted = true; if (ms === 0) { trip = null; Object.assign(cam, homeView()); aim(); } }
    function enter(child) {
      if (child.key !== undefined) return travelTo(toCluster(child));
      selected = {id: child.id};
      if (child.wr * f / child.s.away < 60 || !(child.s.x > 60 && child.s.x < W - 60 && child.s.y > 60 && child.s.y < H - 60)) travelTo(toMemory(child));
      onSelect(child.id);
      schedule();
    }
    function out() {
      if (!focus || !focus.parent) return home();
      const parent = focus.parent;
      parent.parent ? travelTo(toCluster(parent)) : home();
    }
    function touched() { trip = null; fitted = false; moveOn(); }
    function turnBy(yaw, pitch) {
      const at = flying && eye();
      cam.yaw += yaw; cam.pitch = clamp(cam.pitch + pitch, -PITCH, PITCH);
      aim();
      // In flight the head turns and the eye stays; in orbit the eye circles what it looks at.
      if (at) for (const [i, k] of ['x', 'y', 'z'].entries()) cam[k] = at[k] - back[i] * cam.d;
    }
    function slide(a, b, c) {
      cam.x += right[0] * a + up[0] * b + back[0] * c; cam.y += right[1] * a + up[1] * b + back[1] * c; cam.z += right[2] * a + up[2] * b + back[2] * c;
      const far = Math.hypot(cam.x, cam.y, cam.z);
      if (far > 1.5) for (const k of ['x', 'y', 'z']) cam[k] *= 1.5 / far;
    }
    function fly(a, b, ahead) {
      touched(); cursor = hover = null;
      slide(a * local, b * local, -ahead * local);
      schedule();
    }
    // Grow the view around what is under the pointer: that spot keeps its place on the screen.
    // `held` goes on with the spot of the previous step, as the fingers of one pinch do.
    function zoomAt(factor, x = middle(), y = H / 2, held = false) {
      if (flying) return fly(0, 0, clamp(Math.log(factor), -0.6, 0.6) * 0.9);
      touched();
      let depth = cam.d, close = 130;
      const aiming = factor > 1 && !held, under = aiming && hit(x, y, 0);
      if (under && under.s.ok) depth = under.s.depth;
      else if (aiming) for (const c of placed) {
        const gap = Math.hypot(c.s.x - x, c.s.y - y) - c.s.r;
        if (c.s.depth < cam.d * 4 && gap < close) { close = gap; depth = c.s.depth; }
      }
      const whole = homeView(), least = focus && focus.children.size ? Math.min(...[...focus.children.values()].map(c => c.wr)) * 2.2 : 0.05;
      const next = clamp(depth / factor, Math.min(least, cam.d), whole.d * 1.7), k = 1 - next / depth;
      slide((x - middle()) / f * depth * k, (H / 2 - y) / f * depth * k, cam.d - depth);
      cam.d = next;
      // Going back out ends where the map began: centred.
      if (factor < 1) {
        const t = clamp((next - depth) / Math.max(1e-9, whole.d - depth), 0, 1);
        for (const axis of ['x', 'y', 'z']) cam[axis] += (whole[axis] - cam[axis]) * t;
      }
      schedule();
    }
    function pan(dx, dy) {
      touched();
      const step = (flying ? local : cam.d) / f;
      slide(-dx * step, dy * step, 0);
      schedule();
    }
    function setFlight(active) {
      if (active === flying || active && !marks.length) return;
      flying = active;
      keys.clear(); spin = tilt = 0;
      canvas.setAttribute('aria-label', HELP[flying ? 'fly' : 'orbit']);
      options.onFlight(flying);
      if (flying) {
        canvas.focus({preventScroll: true});
        cursor = hover = null;
        travelTo({...cam, x: cam.x - back[0] * cam.d * 0.3, y: cam.y - back[1] * cam.d * 0.3, z: cam.z - back[2] * cam.d * 0.3}, 500);
        return;
      }
      // Orbit whatever is ahead, without moving the picture.
      let best = null, score = Infinity;
      for (const c of marks) {
        const off = Math.hypot(c.s.x - middle(), c.s.y - H / 2) + c.s.depth / local * 12;
        if (c.s.ok && off < score) { best = c; score = off; }
      }
      if (best) { slide(0, 0, cam.d - best.s.depth); cam.d = best.s.depth; }
      schedule();
    }

    // --- View: which clusters are open, and what is still missing.
    function survey(now) {
      const root = groups.get(0), was = new Set(open.map(g => g.key)), before = local, limit = side() * 0.1;
      open = []; marks = []; local = 1;
      const missing = [], queue = root ? [root] : [];
      const weight = g => !g.self ? Infinity : g.self.s.R * (inView(g.self) ? 1 : 0.2);
      while (queue.length) {
        queue.sort((a, b) => weight(b) - weight(a));
        const group = queue.shift();
        if (group.absent) { if (open.length + missing.length < LIMIT.open) missing.push(group.self); continue; }
        if (open.length + missing.length >= LIMIT.open) {
          marks.push(group.self);
          local = Math.min(local, Math.max(group.self.s.away, group.self.wr));
          continue;
        }
        open.push(group);
        group.used = ++tick;
        if (!was.has(group.key)) group.shown = now;
        for (const child of group.children.values()) {
          const {R, away} = project(child);
          child.open = false;
          const wanted = child.key !== undefined && R > limit * (was.has(child.key) ? 0.8 : 1), ready = wanted && groups.get(child.key);
          if (ready) { queue.push(ready); continue; }
          marks.push(child);
          local = Math.min(local, Math.max(away, child.wr));
          // A cluster still to be loaded takes its turn too, or loading would never end at the limit.
          if (wanted && inView(child)) queue.push({self: child, absent: true});
        }
      }
      if (marks.length > LIMIT.marks) marks.length = LIMIT.marks;
      if (!marks.length) local = before;
      focus = root || null;
      for (const group of open) if (group.self) {
        group.self.open = true;
        const gap = Math.hypot(group.wx - cam.x, group.wy - cam.y, group.wz - cam.z);
        if (gap < group.wr && f * group.wr / cam.d > side() * 0.25 && group.wr < focus.wr) focus = group;
      }
      if (flying && !trip && marks.length) {
        // In flight the camera's own scale follows the surroundings; the eye does not move.
        const next = clamp(local, 1e-9, 2);
        slide(0, 0, cam.d - next); cam.d = next;
      }
      return missing;
    }
    function fetchMissing(missing) {
      // Clusters passed on the way are not loaded; those at the destination are.
      if (failed || !rev || trip) return;
      const wanted = missing.sort((a, b) => b.s.R - a.s.R).slice(0, LIMIT.request).map(c => c.key);
      if (pending) {
        if (!pending.keys.length || pending.keys.some(k => wanted.includes(k))) return;
        abort();
      }
      if (wanted.length) load({group: wanted.join(',')}, wanted).then(schedule, fail);
      else if (unsure) {
        // After a rebuild the old spot may be empty space. Then show everything.
        unsure = false;
        if (!marks.some(c => c.s.ok && c.s.r > 3 && c.s.x > 0 && c.s.x < W && c.s.y > 0 && c.s.y < H)) home();
      }
    }
    function schedule() { if (!raf && !dead) raf = requestAnimationFrame(frame); }
    function frame(now) {
      raf = 0;
      const step = Math.min(0.05, Math.max(0, (now - stepped) / 1000));
      stepped = now;
      advance(now);
      if (keys.size) {
        const x = keys.has('d') - keys.has('a'), z = keys.has('w') - keys.has('s'), k = step * 0.9 / (Math.hypot(x, z) || 1);
        fly(x * k, 0, z * k);
      }
      if (spin || tilt) {
        turnBy(spin, tilt);
        spin *= 0.92; tilt *= 0.92;
        if (Math.abs(spin) + Math.abs(tilt) < 2e-4) spin = tilt = 0;
      }
      const goal = options.covered() / 2;
      shift = still() || Math.abs(goal - shift) < 0.5 ? goal : shift + (goal - shift) * 0.22;
      const missing = survey(performance.now());
      draw();
      fetchMissing(missing);
      if (trip || keys.size || spin || tilt || shift !== goal || !still() && open.some(g => performance.now() - g.shown < APPEAR_MS)) schedule();
    }

    // --- Drawing: the look of Explore 3D.
    function readTheme() {
      const token = name => rgb(css(name)), bg = token('--bg'), dark = bg[0] + bg[1] + bg[2] < 380;
      theme = {dark, link: token('--accent'), coral: token('--coral'), font: getComputedStyle(container).fontFamily || 'system-ui, sans-serif',
        ...(dark ? {edge: [5, 6, 20], mid: [16, 18, 50], halo: [7, 8, 26], text: [236, 240, 252], muted: [150, 160, 196], plate: [14, 17, 40], line: [44, 52, 88], shade: [4, 5, 18]}
          : {edge: [232, 236, 243], mid: [253, 253, 251], halo: [252, 252, 250], text: [18, 22, 44], muted: [84, 94, 124], plate: [255, 255, 255], line: [214, 221, 233], shade: [30, 36, 60]})};
      sprites.clear(); widths.clear();
      for (const group of groups.values()) for (const c of group.children.values()) c.tint = color(c.type);
    }
    function sphere(at, x, y, r, tint, gloss) {
      const g = at.createRadialGradient(x - r * 0.35, y - r * 0.42, r * 0.08, x, y, r);
      g.addColorStop(0, rgba(mix(tint, [255, 255, 255], (theme.dark ? 0.55 : 0.45) * gloss)));
      g.addColorStop(0.55, rgba(tint));
      g.addColorStop(1, rgba(mix(tint, theme.shade, 0.38 * gloss)));
      at.fillStyle = g; at.beginPath(); at.arc(x, y, r, 0, 2 * Math.PI); at.fill();
    }
    // One picture per colour and depth step, so hundreds of spheres cost hundreds of copies.
    function sprite(tint, step) {
      const name = tint + step;
      if (!sprites.has(name)) {
        const image = document.createElement('canvas');
        image.width = image.height = 96;
        const base = rgb(tint), lit = theme.dark ? mix(base, [255, 255, 255], 0.12) : base;
        sphere(image.getContext('2d'), 48, 48, 47, mix(lit, theme.mid, step / 8), 1 - step / 10);
        sprites.set(name, image);
      }
      return sprites.get(name);
    }
    // Light around a sphere, or the haze left where a cluster opened. Also copied, never recomputed.
    function glow(tint, inner, x, y, R, alpha) {
      const name = 'glow' + tint + inner;
      if (!sprites.has(name)) {
        const image = document.createElement('canvas');
        image.width = image.height = 128;
        const at = image.getContext('2d'), g = at.createRadialGradient(64, 64, 64 * inner, 64, 64, 64);
        g.addColorStop(0, rgba(tint)); g.addColorStop(0.5, rgba(tint, inner ? 0.5 : 0.52)); g.addColorStop(1, rgba(tint, 0));
        at.fillStyle = g; at.fillRect(0, 0, 128, 128);
        sprites.set(name, image);
      }
      ctx.globalAlpha = alpha;
      ctx.drawImage(sprites.get(name), x - R, y - R, 2 * R, 2 * R);
    }
    function disc(x, y, r) { ctx.beginPath(); ctx.arc(x, y, r, 0, 2 * Math.PI); }
    // Every link belongs to exactly one line, or lies inside one closed cluster. A link that leaves an
    // open cluster starts at the item it belongs to. When both sides are open, one side draws it.
    function linksInView() {
      const list = [], sided = new Set();
      for (let g = focus; g; g = g.parent) sided.add(g.key);
      for (const group of open) {
        for (const [a, b, n] of group.links) {
          const A = group.children.get(a), B = group.children.get(b);
          if (A && B && !A.open && !B.open) list.push({A, B, n});
        }
        for (const [a, b, n] of group.outside) {
          const A = group.children.get(a);
          let mine = group, B;
          while (mine.parent && !(B = mine.parent.children.get(b))) mine = mine.parent;
          if (!A || !B || A.open) continue;
          const first = sided.has(mine.key) !== sided.has(B.key) ? sided.has(mine.key) : mine.key < B.key;
          if (!B.open || first) list.push({A, B, n});
        }
      }
      for (const l of list) l.mine = selected && (l.A.id === selected.id || l.B.id === selected.id) ? 1 : 0;
      list.sort((p, q) => q.mine - p.mine || q.n - p.n);
      list.length = Math.min(list.length, LIMIT.lines);
      let seen = 0;
      for (const l of list) seen += l.n;
      for (const mark of marks) seen += mark.inside;
      hidden = Math.max(0, totals.links - seen);
      lines = list.length;
      return list;
    }
    function draw() {
      if (W < 2 || H < 2) return;
      if (!theme) readTheme();
      const t = theme, now = performance.now(), calm = still();
      ctx.globalAlpha = 1;
      const sky = ctx.createRadialGradient(W / 2, H * 0.42, 0, W / 2, H * 0.42, Math.hypot(W, H) * 0.62);
      sky.addColorStop(0, rgba(t.mid)); sky.addColorStop(1, rgba(t.edge));
      ctx.fillStyle = sky; ctx.fillRect(0, 0, W, H);
      // A cluster's contents spread out from where its sphere was.
      for (const group of open) group.age = calm ? 1 : 1 - Math.pow(1 - clamp((now - group.shown) / APPEAR_MS, 0, 1), 3);
      const place = c => {
        const s = c.s, grow = c.group.age, from = c.group.self && c.group.self.s;
        if (!s.ok) { s.r = 0; s.alpha = 0; return; }
        if (grow < 1 && from && from.ok) { s.x = from.x + (s.x - from.x) * (0.25 + 0.75 * grow); s.y = from.y + (s.y - from.y) * (0.25 + 0.75 * grow); }
        s.fog = clamp(Math.log(s.depth / (cam.d * 0.62)) / Math.log(7), 0, 1) * 0.86;
        // The surroundings stay smaller than the subject.
        s.r = clamp((c.key === undefined ? LEAF : CLUSTER) * f * c.wr / s.depth * (0.4 + 0.6 * grow), 1.2, 62 - 50 * s.fog);
        // Whatever stands between the eye and its subject turns to glass.
        s.alpha = grow * clamp(s.depth / c.wr - 0.35, 0, 1) * (flying ? 1 : clamp((s.depth / cam.d - 0.12) / 0.3, 0, 1));
      };
      for (const group of open) if (group.self) place(group.self);
      for (const c of marks) place(c);
      if (t.dark) ctx.globalCompositeOperation = 'lighter';
      for (const group of open) {
        // Only a soft haze is left of an open cluster, so nothing hides its contents.
        const s = group.self && group.self.s, R = s && s.ok ? f * group.wr / s.depth * 1.05 : 0;
        if (R < 8 || R > Math.max(W, H) || !inView(group.self)) continue;
        glow(rgb(group.self.tint), 0, s.x, s.y, R, 0.155 * (1 - s.fog) * group.age);
      }
      ctx.globalAlpha = 1;
      drawLinks(linksInView());
      ctx.globalCompositeOperation = 'source-over';
      const lift = c => c === cursor ? 2 : selected && c.id === selected.id ? 1 : 0;
      placed = marks.filter(c => c.s.alpha > 0.02 && c.s.x + c.s.r > 0 && c.s.x - c.s.r < W && c.s.y + c.s.r > 0 && c.s.y - c.s.r < H)
        .sort((a, b) => lift(a) - lift(b) || b.s.depth - a.s.depth);
      for (const c of placed) {
        const {x, y, r, fog, alpha} = c.s, picked = selected && c.id === selected.id, step = Math.round(fog * 8);
        if (c.key !== undefined && r > 5 && fog < 0.6 || picked) glow(picked ? t.coral : rgb(c.tint), 0.33, x, y, r * 2.1, alpha * (t.dark ? 0.36 : 0.22) * (1 - fog));
        ctx.globalAlpha = alpha;
        if (r > 3) ctx.drawImage(sprite(c.tint, step), x - r, y - r, 2 * r, 2 * r);
        else { ctx.fillStyle = rgba(mix(rgb(c.tint), t.mid, step / 8)); disc(x, y, r); ctx.fill(); }
        // A ring marks a cluster: there is more inside. A plain sphere is one memory.
        if (c.key !== undefined && r > 3.5) {
          ctx.strokeStyle = rgba(mix(rgb(c.tint), t.dark ? [255, 255, 255] : t.shade, 0.25), 0.75 * (1 - fog)); ctx.lineWidth = r > 12 ? 1.6 : 1.1;
          disc(x, y, r + Math.max(2, r * 0.17)); ctx.stroke();
        }
        if (picked || c === hover) {
          ctx.strokeStyle = rgba(picked ? t.coral : t.text, 0.95); ctx.lineWidth = 2;
          disc(x, y, r + (c.key === undefined ? 4 : Math.max(5, r * 0.17 + 3))); ctx.stroke();
        }
        if (c === cursor) {
          ctx.strokeStyle = rgba(t.text); ctx.lineWidth = 1.5; ctx.setLineDash([3, 3]);
          disc(x, y, r + Math.max(8, r * 0.17 + 6)); ctx.stroke(); ctx.setLineDash([]);
        }
      }
      ctx.globalAlpha = 1;
      drawNames();
      if (flying && !placed.length && marks.length) {
        ctx.fillStyle = rgba(t.text); ctx.font = '500 14px ' + t.font; ctx.textAlign = 'center'; ctx.textBaseline = 'middle';
        ctx.fillText('Nothing ahead. Look around or choose Orbit.', middle(), H / 2);
      }
      const trail = [];
      for (let g = focus; g; g = g.parent) trail.unshift({key: g.key, name: g.name});
      onView({...totals, hidden, newer, trail, loading: Boolean(pending), here: focus ? [...focus.children.values()] : []});
    }
    function drawLinks(list) {
      const t = theme, edge = near() * 1.5, most = Math.log2(1 + list.reduce((m, l) => Math.max(m, l.n), 1));
      const strength = Math.min(1, 1.9 / Math.sqrt(Math.max(1, list.length / 60))), soft = list.length < 500;
      ctx.lineCap = 'round';
      // An end behind the camera is cut where it leaves the view.
      const end = (p, q) => {
        if (p.depth >= edge) return p;
        const k = (edge - p.depth) / (q.depth - p.depth), a = p.a + (q.a - p.a) * k, b = p.b + (q.b - p.b) * k;
        return {x: middle() + f * a / edge, y: H / 2 - f * b / edge};
      };
      for (const {A, B, n, mine} of list.reverse()) {
        const a = A.s, b = B.s;
        if (a.depth < edge && b.depth < edge) continue;
        const p = end(a, b), q = end(b, a);
        if (Math.max(p.x, q.x) < 0 || Math.min(p.x, q.x) > W || Math.max(p.y, q.y) < 0 || Math.min(p.y, q.y) > H) continue;
        const clear = 1 - ((a.fog || 0) + (b.fog || 0)) / 2, weight = Math.log2(1 + n) / most;
        const alpha = Math.min(A.group.age, B.group.age) * (a.ok && b.ok ? Math.max(0.15, Math.min(a.alpha, b.alpha)) : 0.25) * (A.open || B.open ? 0.6 : 1);
        const stroke = (ink, width) => { ctx.strokeStyle = ink; ctx.lineWidth = width; ctx.beginPath(); ctx.moveTo(p.x, p.y); ctx.lineTo(q.x, q.y); ctx.stroke(); };
        if (mine) { stroke(rgba(t.coral, t.dark ? 0.22 : 0.14), 6); stroke(rgba(t.coral, 0.95), 1.8); continue; }
        const ink = (t.dark ? 0.2 : 0.24) + 0.5 * clear * (0.45 + 0.55 * weight), quiet = selected ? 0.55 : 1;
        if (soft) stroke(rgba(t.link, 0.09 * clear * strength * alpha * quiet), 3 + 3 * clear);
        stroke(rgba(t.link, ink * strength * alpha * quiet), 0.6 + clear * (0.5 + 1.1 * weight));
      }
    }
    function measure(text, font) {
      const name = font + text;
      if (!widths.has(name)) { if (widths.size > 3000) widths.clear(); ctx.font = font; widths.set(name, ctx.measureText(text).width); }
      return widths.get(name);
    }
    function fit(text, font, most) {
      if (measure(text, font) <= most) return text;
      let lo = 1, hi = Math.min(text.length, 90);
      while (lo < hi) { const at = (lo + hi + 1) >> 1; if (measure(short(text, at), font) <= most) lo = at; else hi = at - 1; }
      return short(text, lo);
    }
    // Names never overlap each other, a larger sphere or a page control. Order: what is selected or
    // pointed at, open clusters, closed clusters by size, then the nearest memories.
    let names = [];
    function drawNames() {
      const t = theme, small = W < 560, taken = options.overlays(), out = [], from = options.covered() + 4;
      names = [];
      const big = placed.filter(c => c.s.r >= (small ? 3.5 : 7) && c.s.alpha > 0.4).map(c => [c.s.x - c.s.r, c.s.y - c.s.r, 2 * c.s.r, 2 * c.s.r]);
      const crossing = (x, y, w, h) => b => x < b[0] + b[2] + 3 && x + w + 3 > b[0] && y < b[1] + b[3] + 2 && y + h + 2 > b[1];
      const free = (x, y, w, h) => x >= 4 && y >= 4 && x + w <= W - 4 && y + h <= H - 4 && !taken.some(crossing(x, y, w, h)) && !big.some(crossing(x, y, w, h));
      const add = (c, parts, spots, kind) => {
        const w = parts.reduce((sum, p) => sum + measure(p.text, p.font), 0) + (parts.length - 1) * 5 + (kind === 'pill' ? 18 : 4), h = kind === 'pill' ? 26 : kind === 'open' ? 21 : 17;
        let at = spots(w, h).find(([x, y]) => free(x, y, w, h));
        // The name of a whole topic may lie over small spheres, never over another name.
        if (!at && kind === 'open' && !c.group.parent && !focus.parent) at = spots(w, h).find(([x, y]) => x >= 4 && y >= 4 && x + w <= W - 4 && y + h <= H - 4 && !taken.some(crossing(x, y, w, h)));
        if (!at && kind === 'pill') {
          // What is selected or pointed at always has its name, over other spheres if need be.
          const inside = spots(w, h).map(([x, y]) => [clamp(x, from, Math.max(from, W - w - 4)), clamp(y, 4, H - h - 4)]);
          const own = [c.s.x - c.s.r, c.s.y - c.s.r, 2 * c.s.r, 2 * c.s.r], clash = (x, y, list) => list.some(crossing(x, y, w, h));
          at = inside.find(([x, y]) => !clash(x, y, [own, ...taken])) || inside.find(([x, y]) => !clash(x, y, [own])) || inside[3];
        }
        if (!at) return false;
        const item = {c, parts, kind, x: at[0], y: at[1], w, h};
        taken.push([at[0], at[1], w, h]); out.push(item); names.push(item);
        return true;
      };
      const around = ({x, y, r}) => (w, h) => {
        const e = r + 5, k = r * 0.72;
        return [[x + e, y - h / 2], [x - e - w, y - h / 2], [x - w / 2, y - e - h], [x - w / 2, y + e], [x + k + 3, y - k - h], [x - k - 3 - w, y - k - h], [x + k + 3, y + k], [x - k - 3 - w, y + k]];
      };
      const parts = (c, font, ink, most) => {
        const count = c.key === undefined ? null : {text: c.count.toLocaleString(), font: `500 ${small ? 11 : 12}px ${t.font}`, ink: t.muted};
        return [{text: fit(c.name, font, most), font, ink}, ...(count ? [count] : [])];
      };
      const chosen = [...new Set([selected && placed.find(c => c.id === selected.id), cursor, hover])].filter(c => c && !c.open && placed.includes(c));
      for (const c of chosen) add(c, parts(c, `600 ${small ? 13 : 14}px ${t.font}`, t.text, Math.min((W - from) * 0.6, 460)), around(c.s), 'pill');
      for (const group of open) {
        const c = group.self, R = c && c.s.ok && f * c.wr / c.s.depth;
        if (!R || R < 24 || R > side() * 0.46 || !inView(c)) continue;
        // Next to what is drawn of its contents, not to the empty edge of its space.
        const seen = [...group.children.values()].map(k => k.s).filter(k => k.r > 0);
        if (!seen.length) continue;
        const [x0, x1, y0, y1] = [Math.min(...seen.map(k => k.x - k.r)), Math.max(...seen.map(k => k.x + k.r)), Math.min(...seen.map(k => k.y - k.r)), Math.max(...seen.map(k => k.y + k.r))];
        const x = (x0 + x1) / 2, y = (y0 + y1) / 2;
        add(c, parts(c, `650 ${small ? 12.5 : c.s.fog > 0.6 ? 13 : 15}px ${t.font}`, c.s.fog > 0.6 ? mix(t.text, t.muted, 0.7) : t.text, small ? 130 : 240),
          (w, h) => [[x - w / 2, y0 - h - 5], [x - w / 2, y1 + 5], [x0, y0 - h - 5], [x1 - w, y0 - h - 5], [x0, y1 + 5], [x1 - w, y1 + 5], [x1 + 5, y - h / 2], [x0 - 5 - w, y - h / 2],
            [x - w / 2, y0 + 2], [x - w / 2, y1 - h - 2], [x - w / 2, y - h / 2]], 'open');
      }
      for (const c of placed) if (c.key !== undefined && !c.group.parent && !chosen.includes(c)) add(c, parts(c, `650 ${small ? 12.5 : 15}px ${t.font}`, t.text, small ? 130 : 240), around(c.s), 'open');
      const budget = out.length + Math.max(9, Math.round(W * H / 26000)), hot = new Set();
      if (selected) for (const g of open) for (const [a, b] of g.links) { if (a === selected.id) hot.add(b); if (b === selected.id) hot.add(a); }
      const rest = placed.filter(c => !chosen.includes(c) && !(c.key !== undefined && !c.group.parent) && c.s.alpha > 0.5 && c.s.r > (c.key === undefined ? 5 : 3.5))
        .sort((a, b) => hot.has(idOf(b)) - hot.has(idOf(a)) || (b.key !== undefined) - (a.key !== undefined) || b.s.r - a.s.r || (idOf(a) < idOf(b) ? -1 : 1));
      for (const c of rest) {
        if (out.length >= budget) break;
        const cluster = c.key !== undefined, ink = mix(t.text, c.s.fog > 0.4 ? t.muted : t.text, 0.8);
        add(c, parts(c, `${cluster ? 600 : 450} ${small ? 11.5 : 12.5}px ${t.font}`, ink, Math.min(W * 0.4, cluster ? 190 : 120 + c.s.r * 6)), around(c.s), 'name');
      }
      ctx.textBaseline = 'middle'; ctx.textAlign = 'left'; ctx.lineJoin = 'round';
      for (const {c, parts, kind, x, y, w, h} of out) {
        if (kind === 'pill') {
          const picked = selected && c.id === selected.id;
          ctx.fillStyle = rgba(t.plate, 0.95); ctx.strokeStyle = rgba(picked ? t.coral : t.line, 0.95); ctx.lineWidth = picked ? 1.5 : 1;
          ctx.beginPath(); ctx.roundRect(x, y, w, h, h / 2); ctx.fill(); ctx.stroke();
        }
        let at = x + (kind === 'pill' ? 9 : 2);
        for (const {text, font, ink} of parts) {
          ctx.font = font;
          if (kind !== 'pill') { ctx.strokeStyle = rgba(t.halo, 0.88); ctx.lineWidth = 4; ctx.strokeText(text, at, y + h / 2 + 0.5); }
          ctx.fillStyle = rgba(ink); ctx.fillText(text, at, y + h / 2 + 0.5);
          at += measure(text, font) + 5;
        }
      }
    }

    // --- Input.
    const pointers = new Map();
    let moved = 0, pinch = 0, held = false, sliding = false, dragged = 0, coast = null, tapped = {at: 0, x: 0, y: 0};
    const spot = event => { const box = canvas.getBoundingClientRect(); return {x: event.clientX - box.left, y: event.clientY - box.top}; };
    // The nearest sphere under the pointer wins, exactly as drawn. Its name belongs to it.
    function hit(x, y, slop) {
      let best = null;
      for (let i = placed.length - 1; i >= 0; i--) {
        const c = placed[i], gap = Math.hypot(c.s.x - x, c.s.y - y) - Math.max(c.s.r, 3);
        if (gap <= 0 && c.s.alpha > 0.3) return c;
        if (gap < slop && c.s.alpha > 0.3 && (!best || gap < best.gap)) best = {c, gap};
      }
      const name = names.find(n => x >= n.x && x <= n.x + n.w && y >= n.y && y <= n.y + n.h);
      return name ? name.c : best && best.c;
    }
    function settle() {
      const [a, b] = [...pointers.values()];
      pinch = b ? Math.hypot(a.x - b.x, a.y - b.y) : 0; held = false;
    }
    canvas.addEventListener('pointerdown', event => {
      if (event.button === 1 || event.button > 2) return;
      canvas.setPointerCapture(event.pointerId);
      if (!pointers.size) { moved = 0; sliding = event.button === 2 || event.shiftKey; }
      pointers.set(event.pointerId, spot(event));
      if (pointers.size > 1) moved = 99;
      trip = cursor = null; spin = tilt = 0; coast = null;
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
      const after = [...pointers.values()], center = list => list.slice(0, 2).reduce((m, p) => ({x: m.x + p.x / Math.min(2, list.length), y: m.y + p.y / Math.min(2, list.length)}), {x: 0, y: 0});
      const m0 = center(before), m1 = center(after), dx = m1.x - m0.x, dy = m1.y - m0.y;
      moved += Math.hypot(dx, dy);
      if (moved < 5) return;
      hover = null;
      canvas.style.cursor = 'grabbing';
      if (after.length > 1) {
        pan(dx, dy);
        const wide = Math.hypot(after[0].x - after[1].x, after[0].y - after[1].y);
        if (pinch > 0 && wide > 0) { zoomAt(wide / pinch, m1.x, m1.y, held); held = held || wide > pinch; }
        pinch = wide;
      } else if (sliding) pan(dx, dy);
      else {
        touched();
        turnBy(-dx * 0.007, dy * 0.007);
        // After release the turn goes on for a moment.
        coast = flying || still() ? null : [clamp(-dx * 0.007, -0.12, 0.12), clamp(dy * 0.007, -0.12, 0.12)];
        dragged = event.timeStamp;
        schedule();
      }
    });
    function release(event) {
      if (!pointers.delete(event.pointerId)) return;
      settle();
      canvas.style.cursor = 'grab';
      if (event.type !== 'pointerup' || pointers.size) return;
      if (moved >= 5) {
        if (coast && event.timeStamp - dragged < 80) { [spin, tilt] = coast; schedule(); }
        coast = null;
        return;
      }
      if (sliding) return;
      const at = spot(event), found = hit(at.x, at.y, event.pointerType === 'touch' ? 14 : 4), now = performance.now();
      const twice = now - tapped.at < 320 && Math.hypot(at.x - tapped.x, at.y - tapped.y) < 24;
      tapped = {at: now, ...at};
      if (found) enter(found);
      else if (twice) zoomAt(2, at.x, at.y);
      else if (selected) { selected = null; onSelect(null); schedule(); }
    }
    canvas.addEventListener('pointerup', release);
    canvas.addEventListener('pointercancel', release);
    canvas.addEventListener('pointerleave', () => { if (hover) { hover = null; schedule(); } });
    canvas.addEventListener('contextmenu', event => event.preventDefault());
    canvas.addEventListener('wheel', event => {
      event.preventDefault();
      const at = spot(event), unit = event.deltaMode === 1 ? 24 : event.deltaMode === 2 ? 300 : 1;
      spin = tilt = 0;
      zoomAt(Math.exp(-clamp(event.deltaY * unit, -240, 240) * (event.ctrlKey ? 0.01 : 0.0018)), at.x, at.y);
    }, {passive: false});
    function walk(dx, dy) {
      const from = cursor && placed.includes(cursor) ? cursor.s : null, x = from ? from.x : middle(), y = from ? from.y : H / 2;
      let best = null, score = Infinity;
      for (const c of placed) {
        const s = c.s, ox = s.x - x, oy = s.y - y;
        if (s === from || s.x < 0 || s.x > W || s.y < 0 || s.y > H || s.alpha < 0.3) continue;
        const along = ox * dx + oy * dy, across = Math.abs(ox * dy) + Math.abs(oy * dx);
        if (from && along <= across * 0.5) continue;
        const value = from ? along + across * 2 : Math.hypot(ox, oy) + (c.key === undefined ? 0 : -40);
        if (value < score) { best = c; score = value; }
      }
      if (!best) return;
      cursor = best;
      live.textContent = best.key === undefined ? best.name : `${best.name}, ${best.count.toLocaleString()} memories`;
      schedule();
    }
    canvas.addEventListener('keydown', event => {
      if (event.ctrlKey || event.metaKey || event.altKey) return;
      const arrow = {ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1]}[event.key], letter = event.key.toLowerCase();
      if (flying && 'wasd'.includes(letter)) {
        if (!keys.size) stepped = performance.now();
        keys.add(letter);
        // A tap moves a little even when it ends before the next frame.
        if (!event.repeat) fly(((letter === 'd') - (letter === 'a')) * 0.04, 0, ((letter === 'w') - (letter === 's')) * 0.04);
        schedule();
      } else if (arrow && event.shiftKey) { touched(); turnBy(-arrow[0] * 0.15, arrow[1] * 0.15); schedule(); }
      else if (arrow) walk(...arrow);
      else if (event.key === 'Enter' || event.key === ' ') cursor && placed.includes(cursor) ? enter(cursor) : walk(0, 0);
      else if (event.key === '+' || event.key === '=') zoomAt(1.5);
      else if (event.key === '-') zoomAt(1 / 1.5);
      else if (event.key === '0' || event.key === 'Home') home();
      else if (event.key === 'Escape' && flying) setFlight(false);
      else if (event.key === 'Escape' && !selected) out();
      else return;
      event.preventDefault();
      event.stopPropagation();
    });
    canvas.addEventListener('keyup', event => keys.delete(event.key.toLowerCase()));
    canvas.addEventListener('blur', () => { keys.clear(); if (cursor) { cursor = null; schedule(); } });

    function resize() {
      const w = container.clientWidth, h = container.clientHeight, ratio = Math.min(2, window.devicePixelRatio || 1);
      if (w < 2 || h < 2) return;
      const first = W < 2;
      W = w; H = h; f = side() / 2 / Math.tan(FOV / 2);
      canvas.width = Math.round(w * ratio); canvas.height = Math.round(h * ratio);
      ctx.setTransform(ratio, 0, 0, ratio, 0, 0);
      if (groups.size && (fitted || first)) { trip = null; Object.assign(cam, homeView()); aim(); }
      // Setting the size clears the canvas; paint now, not a blank frame later.
      survey(performance.now()); draw();
      schedule();
    }
    const resizer = new ResizeObserver(resize);
    resizer.observe(container);
    // An idle map must not keep showing something that was forgotten meanwhile.
    function recheck() {
      if (dead || document.hidden || !rev || pending || trip || pointers.size || Date.now() - checkedAt < RECHECK_MS * 0.9) return;
      load({group: '0'}).then(schedule, () => {});
    }
    const timer = setInterval(recheck, RECHECK_MS / 6);
    document.addEventListener('visibilitychange', recheck);
    aim();
    resize();

    return {
      show(nextScope) { scope = nextScope; setFlight(false); clear(); fitted = true; onMessage('Loading memories…'); draw(); return start(true); },
      reload() { clear(); options.onInvalidate(); draw(); return start(false); },
      async goTo(id) {
        trip = null;
        try {
          const reply = await load({at: id});
          if (reply === null || reply === false && !await load({at: id})) return;
          onMessage(null);
          for (const group of groups.values()) {
            const leaf = group.children.get(id);
            if (!leaf || leaf.key !== undefined) continue;
            selected = {id}; unsure = false;
            travelTo(toMemory(leaf), 900);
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
      open(key) { const g = groups.get(key); if (g) g.parent ? travelTo(toCluster(g)) : home(); },
      deselect() { selected = null; schedule(); },
      setFlight,
      flying: () => flying,
      refresh() { theme = null; schedule(); },
      focus: () => canvas.focus({preventScroll: true}),
      stats: () => ({groups: groups.size, open: open.length, marks: marks.length, lines, hidden, rev, cam: {...cam}, eye: eye(),
        focus: focus && focus.name, pending: Boolean(pending), moving: Boolean(trip || spin || tilt || raf), flying, hover: hover && idOf(hover),
        at: marks.concat(open.map(g => g.self).filter(Boolean)).map(c => ({id: idOf(c), name: c.name, open: c.open, p: [c.wx, c.wy, c.wz], own: c.wr,
          x: c.s.x, y: c.s.y, r: c.s.r, depth: c.s.depth, alpha: c.s.alpha}))}),
      destroy() {
        dead = true;
        setFlight(false);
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
