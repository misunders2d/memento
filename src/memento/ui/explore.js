// Optional 3D memory explorer: a dependency-free Canvas 2D renderer with its own perspective camera.
// Contract: window.createExplorer(container, {onSelect, color, reducedMotion}) -> {update, reset, zoom, destroy}.
// Frames are drawn only on demand: tweens and inertia request frames until they settle, then nothing runs.
(function () {
  'use strict';
  const FOV = 50 * Math.PI / 180, K = 26, PITCH = 1.35, LABEL_CHARS = 34, FOCUS_CHARS = 72;
  const clamp = (v, lo, hi) => Math.max(lo, Math.min(hi, v));
  const ease = t => t < 0.5 ? 4 * t * t * t : 1 - Math.pow(-2 * t + 2, 3) / 2;
  const angle = a => Math.atan2(Math.sin(a), Math.cos(a));

  function hash(text) {
    let h = 2166136261;
    for (let i = 0; i < text.length; i++) h = Math.imul(h ^ text.charCodeAt(i), 16777619);
    return h >>> 0;
  }
  function seeded(seed) {
    return () => {
      seed = (seed + 0x6D2B79F5) | 0;
      let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
      t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
      return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
    };
  }
  function parse(value, fallback) {
    const s = String(value || '').trim();
    let m = /^#([0-9a-f]{3}|[0-9a-f]{6})$/i.exec(s);
    if (m) {
      const h = m[1].length === 3 ? m[1].replace(/./g, c => c + c) : m[1];
      return [0, 2, 4].map(i => parseInt(h.slice(i, i + 2), 16));
    }
    m = /^rgba?\(([^)]+)\)/i.exec(s);
    return m ? m[1].split(/[ ,/]+/).slice(0, 3).map(Number) : fallback;
  }
  const mix = (a, b, t) => [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t];
  const rgba = (c, a = 1) => `rgba(${c[0] | 0},${c[1] | 0},${c[2] | 0},${a})`;
  const clip = (text, n) => text.length > n ? text.slice(0, n - 1).trimEnd() + '…' : text;

  // Fruchterman-Reingold in 3D, seeded from ids. Known nodes stay pinned; new ones start beside a placed neighbour and relax.
  function layout(list, pairs, adj, memo) {
    const n = list.length, P = new Float64Array(n * 3), F = new Float64Array(n * 3), placed = new Uint8Array(n);
    let known = 0;
    list.forEach((node, i) => { const m = memo.get(node.id); if (m) { P.set(m, i * 3); placed[i] = 1; known++; } });
    const spread = K * Math.cbrt(n + 1);
    list.forEach((node, i) => {
      if (placed[i]) return;
      const rnd = seeded(hash(node.id)), anchor = adj[i].find(j => placed[j]);
      const u = rnd() * 2 - 1, a = rnd() * 2 * Math.PI, s = Math.sqrt(1 - u * u);
      const r = anchor === undefined ? spread * Math.cbrt(rnd()) : K * (0.6 + 0.4 * rnd());
      for (let d = 0; d < 3; d++) P[i * 3 + d] = (anchor === undefined ? 0 : P[anchor * 3 + d]) + r * [s * Math.cos(a), u, s * Math.sin(a)][d];
      placed[i] = 2;
    });
    if (known === n) { list.forEach((node, i) => { node.to = [P[i * 3], P[i * 3 + 1], P[i * 3 + 2]]; }); return; }
    const warm = known > n / 2, iterations = warm ? 90 : 260;
    let t = warm ? K * 0.6 : K * 1.6;
    const cool = Math.pow(0.03, 1 / iterations), K2 = K * K;
    for (let it = 0; it < iterations; it++) {
      F.fill(0);
      for (let i = 0; i < n; i++) {
        const ix = i * 3;
        for (let j = i + 1; j < n; j++) {
          const jx = j * 3, dx = P[ix] - P[jx], dy = P[ix + 1] - P[jx + 1], dz = P[ix + 2] - P[jx + 2];
          const f = K2 / Math.max(dx * dx + dy * dy + dz * dz, 0.01);
          F[ix] += dx * f; F[ix + 1] += dy * f; F[ix + 2] += dz * f;
          F[jx] -= dx * f; F[jx + 1] -= dy * f; F[jx + 2] -= dz * f;
        }
      }
      for (let p = 0; p < pairs.length; p += 2) {
        const ix = pairs[p] * 3, jx = pairs[p + 1] * 3;
        const dx = P[ix] - P[jx], dy = P[ix + 1] - P[jx + 1], dz = P[ix + 2] - P[jx + 2];
        const f = Math.sqrt(dx * dx + dy * dy + dz * dz) / K;
        F[ix] -= dx * f; F[ix + 1] -= dy * f; F[ix + 2] -= dz * f;
        F[jx] += dx * f; F[jx + 1] += dy * f; F[jx + 2] += dz * f;
      }
      for (let i = 0; i < n; i++) {
        const ix = i * 3;
        for (let d = 0; d < 3; d++) F[ix + d] -= P[ix + d] * 0.04;
        if (placed[i] === 1) continue;
        const len = Math.hypot(F[ix], F[ix + 1], F[ix + 2]) || 1, step = Math.min(len, t) / len;
        for (let d = 0; d < 3; d++) P[ix + d] += F[ix + d] * step;
      }
      t *= cool;
    }
    if (!known) {
      const c = [0, 0, 0];
      for (let i = 0; i < n * 3; i++) c[i % 3] += P[i] / n;
      for (let i = 0; i < n * 3; i++) P[i] -= c[i % 3];
    }
    list.forEach((node, i) => { const p = [P[i * 3], P[i * 3 + 1], P[i * 3 + 2]]; memo.set(node.id, p); node.to = p; });
  }

  window.createExplorer = function createExplorer(container, options = {}) {
    const onSelect = options.onSelect || (() => {}), colorOf = options.color || (() => '#888888');
    const reduced = !!options.reducedMotion;
    const canvas = document.createElement('canvas'), live = document.createElement('div');
    canvas.tabIndex = 0;
    canvas.setAttribute('role', 'application');
    canvas.setAttribute('aria-roledescription', '3D memory map');
    canvas.setAttribute('aria-label', 'Memory map. Arrow keys move between memories, Enter opens one, Shift with arrows orbits, plus and minus zoom, 0 resets the view.');
    Object.assign(canvas.style, {position: 'absolute', inset: '0', width: '100%', height: '100%', display: 'block',
      touchAction: 'none', outlineOffset: '-2px', cursor: 'grab'});
    live.setAttribute('aria-live', 'polite');
    Object.assign(live.style, {position: 'absolute', width: '1px', height: '1px', overflow: 'hidden', clipPath: 'inset(50%)', whiteSpace: 'nowrap'});
    container.append(canvas, live);
    const ctx = canvas.getContext('2d'), memo = new Map(), widths = new Map();
    const cam = {x: 0, y: 0, z: 0, d: 400, yaw: 0.6, pitch: 0.32};
    let nodes = [], edges = [], byId = new Map(), focus = -1, hover = -1, cursor = -1;
    let W = 0, H = 0, f = 1, fitD = 400, center = [0, 0, 0], radius = K, floorY = 0;
    let theme = null, posAnim = null, camAnim = null, spin = 0, tilt = 0, raf = 0, dead = false;

    function readTheme() {
      const s = getComputedStyle(container), v = (name, fb) => parse(s.getPropertyValue(name), fb);
      theme = {bg: v('--bg', [247, 247, 245]), surface: v('--surface', [255, 255, 255]), text: v('--text', [29, 31, 35]),
        muted: v('--muted', [107, 112, 121]), line: v('--line', [223, 225, 228]), edge: v('--edge', [195, 199, 206]),
        accent: v('--accent', [47, 111, 222]), font: s.fontFamily || 'system-ui, sans-serif'};
      theme.dark = theme.bg[0] + theme.bg[1] + theme.bg[2] < 384;
      for (const node of nodes) node.color = parse(colorOf(node.data), theme.muted);
      widths.clear();
    }

    function resize() {
      const rect = container.getBoundingClientRect(), dpr = Math.min(2, window.devicePixelRatio || 1);
      W = Math.round(rect.width); H = Math.round(rect.height);
      canvas.width = Math.max(1, Math.round(W * dpr)); canvas.height = Math.max(1, Math.round(H * dpr));
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      f = Math.min(W, H) / 2 / Math.tan(FOV / 2);
      render();
    }

    // Camera space: yaw about Y, then pitch about X; the eye sits cam.d in front of the target.
    function project(p, out) {
      const rx = p[0] - cam.x, ry = p[1] - cam.y, rz = p[2] - cam.z, cy = Math.cos(cam.yaw), sy = Math.sin(cam.yaw);
      const cp = Math.cos(cam.pitch), sp = Math.sin(cam.pitch), x1 = rx * cy - rz * sy, z1 = rx * sy + rz * cy;
      const y2 = ry * cp - z1 * sp, depth = cam.d - (ry * sp + z1 * cp);
      out.depth = depth;
      out.ok = depth > Math.max(1, cam.d * 0.04);
      out.x = W / 2 + f * x1 / depth; out.y = H / 2 - f * y2 / depth;
      return out;
    }
    function toWorld(x, y, z) {
      const cp = Math.cos(cam.pitch), sp = Math.sin(cam.pitch), cy = Math.cos(cam.yaw), sy = Math.sin(cam.yaw);
      const wy = y * cp + z * sp, z1 = -y * sp + z * cp;
      return [x * cy + z1 * sy, wy, -x * sy + z1 * cy];
    }

    function schedule() { if (!raf && !dead) raf = requestAnimationFrame(frame); }
    function frame(now) {
      raf = 0;
      let active = false;
      if (posAnim) {
        const e = ease(Math.min(1, (now - posAnim.t0) / posAnim.dur));
        for (const node of nodes) for (let d = 0; d < 3; d++) node.p[d] = node.from[d] + (node.to[d] - node.from[d]) * e;
        if (e >= 1) posAnim = null; else active = true;
      }
      if (camAnim) {
        const e = ease(Math.min(1, (now - camAnim.t0) / camAnim.dur));
        for (const key in camAnim.to) cam[key] = camAnim.from[key] + (camAnim.to[key] - camAnim.from[key]) * e;
        if (e >= 1) camAnim = null; else active = true;
      }
      if (spin || tilt) {
        cam.yaw += spin; cam.pitch = clamp(cam.pitch + tilt, -PITCH, PITCH);
        spin *= 0.92; tilt *= 0.92;
        if (Math.abs(spin) + Math.abs(tilt) < 2e-4) spin = tilt = 0; else active = true;
      }
      render();
      if (active) schedule();
    }

    function flyTo(to, dur = 700) {
      if ('yaw' in to) to.yaw = cam.yaw + angle(to.yaw - cam.yaw);
      spin = tilt = 0;
      if (reduced) { Object.assign(cam, to); camAnim = null; render(); return; }
      const from = {};
      for (const key in to) from[key] = cam[key];
      camAnim = {from, to, t0: performance.now(), dur};
      schedule();
    }
    const limitD = d => clamp(d, K * 0.8, fitD * 4);

    function render() {
      if (!theme || W < 2 || H < 2) return;
      const t = theme;
      ctx.clearRect(0, 0, W, H);
      const glow = ctx.createRadialGradient(W / 2, H * 0.45, 0, W / 2, H * 0.45, Math.hypot(W, H) * 0.6);
      glow.addColorStop(0, rgba(mix(t.bg, t.surface, t.dark ? 0.9 : 1), 1));
      glow.addColorStop(1, rgba(t.bg, 1));
      ctx.fillStyle = glow; ctx.fillRect(0, 0, W, H);
      if (!nodes.length) return;
      const q = {};
      // A faint floor below the cloud gives orbiting a horizon.
      ctx.lineWidth = 1;
      ctx.strokeStyle = rgba(t.line, t.dark ? 0.9 : 1);
      for (const ring of [0.45, 0.8, 1.15]) {
        ctx.beginPath();
        let pen = false;
        for (let s = 0; s <= 72; s++) {
          const a = s / 72 * 2 * Math.PI;
          project([center[0] + Math.cos(a) * radius * ring, floorY, center[2] + Math.sin(a) * radius * ring], q);
          if (!q.ok) { pen = false; continue; }
          pen ? ctx.lineTo(q.x, q.y) : ctx.moveTo(q.x, q.y);
          pen = true;
        }
        ctx.stroke();
      }
      let near = Infinity, far = -Infinity;
      for (const node of nodes) {
        const s = project(node.p, node.s);
        if (!s.ok) continue;
        s.r = clamp(node.size * f / s.depth, 1.5, 30);
        near = Math.min(near, s.depth); far = Math.max(far, s.depth);
      }
      const span = Math.max(far - near, 1), lit = hover >= 0 ? hover : focus;
      const ring = lit >= 0 ? new Set(nodes[lit].adj).add(lit) : null;
      for (const node of nodes) node.fog = node.s.ok ? 0.62 * (node.s.depth - near) / span + (ring && !ring.has(node.i) ? 0.3 : 0) : 1;

      // Edges: context first, then the lit node's relations in accent with direction marks.
      ctx.lineCap = 'round';
      const hot = [];
      for (const edge of edges) {
        const a = nodes[edge.a].s, b = nodes[edge.b].s;
        if (!a.ok || !b.ok) continue;
        if (lit >= 0 && (edge.a === lit || edge.b === lit)) { hot.push(edge); continue; }
        ctx.strokeStyle = rgba(t.edge, clamp(1 - (nodes[edge.a].fog + nodes[edge.b].fog) * 0.55, 0.12, 0.9));
        ctx.lineWidth = 1;
        ctx.beginPath(); ctx.moveTo(a.x, a.y); ctx.lineTo(b.x, b.y); ctx.stroke();
      }
      ctx.strokeStyle = ctx.fillStyle = rgba(t.accent, 0.9);
      ctx.lineWidth = 1.8;
      for (const edge of hot) {
        const a = nodes[edge.a].s, b = nodes[edge.b].s, dx = b.x - a.x, dy = b.y - a.y, len = Math.hypot(dx, dy) || 1;
        ctx.beginPath(); ctx.moveTo(a.x, a.y); ctx.lineTo(b.x, b.y); ctx.stroke();
        if (len < b.r + 14) continue;
        const ux = dx / len, uy = dy / len, tx = b.x - ux * (b.r + 3), ty = b.y - uy * (b.r + 3);
        ctx.beginPath(); ctx.moveTo(tx, ty);
        ctx.lineTo(tx - ux * 8 - uy * 4, ty - uy * 8 + ux * 4); ctx.lineTo(tx - ux * 8 + uy * 4, ty - uy * 8 - ux * 4);
        ctx.fill();
      }

      // Nodes back to front, shaded as spheres and fogged toward the background with depth.
      // The focus, cursor and hovered node draw last so nothing nearer can hide the subject; hit testing uses the same order.
      const order = nodes.filter(node => node.s.ok).sort((a, b) => lift(a) - lift(b) || b.s.depth - a.s.depth);
      const shade = t.dark ? [0, 0, 0] : [40, 44, 52];
      for (const node of order) {
        const {x, y, r} = node.s, c = mix(node.color, t.bg, Math.min(node.fog, 0.85));
        const g = ctx.createRadialGradient(x - r * 0.35, y - r * 0.4, r * 0.1, x, y, r);
        g.addColorStop(0, rgba(mix(c, [255, 255, 255], 0.42)));
        g.addColorStop(0.6, rgba(c));
        g.addColorStop(1, rgba(mix(c, shade, 0.28)));
        if (node.i === focus) {
          ctx.fillStyle = rgba(t.accent, 0.16);
          ctx.beginPath(); ctx.arc(x, y, r + 9, 0, 2 * Math.PI); ctx.fill();
        }
        ctx.fillStyle = g;
        ctx.beginPath(); ctx.arc(x, y, r, 0, 2 * Math.PI); ctx.fill();
        if (node.i === focus || node.i === hover) {
          ctx.strokeStyle = rgba(node.i === focus ? t.accent : t.text, 0.95); ctx.lineWidth = 2;
          ctx.beginPath(); ctx.arc(x, y, r + 3, 0, 2 * Math.PI); ctx.stroke();
        }
        if (node.i === cursor) {
          ctx.strokeStyle = rgba(t.text); ctx.lineWidth = 1.5; ctx.setLineDash([3, 3]);
          ctx.beginPath(); ctx.arc(x, y, r + 6, 0, 2 * Math.PI); ctx.stroke(); ctx.setLineDash([]);
        }
      }
      labels(order, hot, lit, ring);
    }

    // Greedy, non-overlapping labels in a stable priority order so orbiting does not make them flicker.
    function labels(order, hot, lit, ring) {
      const t = theme, boxes = [], plain = `12px ${t.font}`, strong = `600 13px ${t.font}`, small = `11px ${t.font}`;
      const fits = (x, y, w, h) => x >= 2 && y >= 2 && x + w <= W - 2 && y + h <= H - 2 &&
        !boxes.some(b => x < b[0] + b[2] + 3 && x + w + 3 > b[0] && y < b[1] + b[3] + 2 && y + h + 2 > b[1]);
      const width = (text, font) => {
        const key = font + '\n' + text;
        if (!widths.has(key)) { ctx.font = font; widths.set(key, ctx.measureText(text).width); }
        return widths.get(key);
      };
      const out = [];
      const put = (text, font, sx, sy, r, color, edge) => {
        const w = width(text, font) + 10, h = edge ? 16 : 20;
        const spots = edge ? [[sx - w / 2, sy - h / 2], [sx - w / 2, sy - h - 4], [sx - w / 2, sy + 4]]
          : [[sx + r + 5, sy - h / 2], [sx - r - 5 - w, sy - h / 2], [sx - w / 2, sy - r - 4 - h], [sx - w / 2, sy + r + 4]];
        for (const [x, y] of spots) if (fits(x, y, w, h)) { boxes.push([x, y, w, h]); out.push({text, font, x, y, w, h, color, edge}); return; }
      };
      for (const i of new Set([focus, hover, cursor])) {
        if (i < 0 || !nodes[i].s.ok) continue;
        put(clip(nodes[i].label, FOCUS_CHARS), strong, nodes[i].s.x, nodes[i].s.y, nodes[i].s.r, t.text);
      }
      for (const edge of hot.slice(0, 16)) {
        const a = nodes[edge.a].s, b = nodes[edge.b].s;
        put(clip(edge.rel, 28), small, (a.x + b.x) / 2, (a.y + b.y) / 2, 0, mix(t.accent, t.text, 0.35), true);
      }
      const budget = Math.max(10, Math.round(W * H / 16000));
      const rest = order.filter(node => node.i !== focus && node.i !== hover && node.i !== cursor && node.s.r > 2.5)
        .sort((a, b) => b.rank + (ring && ring.has(b.i) ? 10 : 0) - a.rank - (ring && ring.has(a.i) ? 10 : 0) || a.i - b.i);
      for (const node of rest) {
        if (out.length >= budget) break;
        if (ring && !ring.has(node.i) && node.fog > 0.6) continue;
        put(clip(node.label, LABEL_CHARS), plain, node.s.x, node.s.y, node.s.r, node.fog > 0.45 ? t.muted : t.text);
      }
      for (const l of out) {
        ctx.fillStyle = rgba(t.surface, l.edge ? 0.92 : 0.84);
        ctx.strokeStyle = rgba(t.line, 0.9); ctx.lineWidth = 1;
        ctx.beginPath();
        ctx.roundRect ? ctx.roundRect(l.x, l.y, l.w, l.h, l.h / 2) : ctx.rect(l.x, l.y, l.w, l.h);
        ctx.fill(); ctx.stroke();
        ctx.font = l.font; ctx.fillStyle = rgba(l.color); ctx.textBaseline = 'middle';
        ctx.fillText(l.text, l.x + 5, l.y + l.h / 2 + 0.5);
      }
    }

    const lift = node => node.i === hover ? 3 : node.i === cursor ? 2 : node.i === focus ? 1 : 0;
    function hit(x, y, slop) {
      let best = null;
      for (const node of nodes) {
        const s = node.s;
        if (s.ok && (s.x - x) ** 2 + (s.y - y) ** 2 <= (s.r + slop) ** 2 &&
          (!best || lift(node) - lift(best) || best.s.depth - s.depth) > 0) best = node;
      }
      return best ? best.i : -1;
    }
    function announce(i, prefix = '') {
      if (i < 0) return;
      const node = nodes[i];
      live.textContent = `${prefix}${node.label}, ${node.data.type || 'memory'}, ${node.adj.length} connection${node.adj.length === 1 ? '' : 's'}`;
    }
    function activate(i) {
      focus = i; cursor = i; announce(i, 'Opening ');
      render();
      onSelect(nodes[i].id);
    }
    function frameNode(i) {
      const s = nodes[i].s;
      if (!s.ok || s.x < W * 0.15 || s.x > W * 0.85 || s.y < H * 0.15 || s.y > H * 0.85) {
        flyTo({x: nodes[i].p[0], y: nodes[i].p[1], z: nodes[i].p[2]}, 450);
      } else render();
    }

    // Arrow keys walk to the nearest memory in that screen direction.
    function step(dx, dy) {
      if (cursor < 0) {
        cursor = focus >= 0 ? focus : nodes.reduce((best, node) => node.s.ok && (best < 0 ||
          Math.hypot(node.s.x - W / 2, node.s.y - H / 2) < Math.hypot(nodes[best].s.x - W / 2, nodes[best].s.y - H / 2)) ? node.i : best, -1);
      } else {
        const from = nodes[cursor].s;
        let best = -1, score = Infinity;
        for (const node of nodes) {
          if (node.i === cursor || !node.s.ok) continue;
          const vx = node.s.x - from.x, vy = node.s.y - from.y, dist = Math.hypot(vx, vy) || 1, cos = (vx * dx + vy * dy) / dist;
          if (cos < 0.5) continue;
          const value = dist * (2 - cos);
          if (value < score) { score = value; best = node.i; }
        }
        if (best >= 0) cursor = best;
      }
      if (cursor >= 0) { announce(cursor); frameNode(cursor); }
    }

    function onKey(e) {
      if (!nodes.length || e.altKey || e.ctrlKey || e.metaKey) return;
      const dir = {ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1]}[e.key];
      if (dir && e.shiftKey) {
        spin = tilt = 0; camAnim = null;
        cam.yaw -= dir[0] * 0.15; cam.pitch = clamp(cam.pitch + dir[1] * 0.15, -PITCH, PITCH);
        render();
      } else if (dir) step(dir[0], dir[1]);
      else if ((e.key === 'Enter' || e.key === ' ') && cursor >= 0) activate(cursor);
      else if (e.key === '+' || e.key === '=') zoom(1.4);
      else if (e.key === '-' || e.key === '_') zoom(1 / 1.4);
      else if (e.key === '0' || e.key === 'Home') reset();
      else if (e.key === 'Escape' && (cursor >= 0 || hover >= 0)) { cursor = hover = -1; render(); }
      else return;
      e.preventDefault();
    }

    // Pointer Events cover mouse, pen and touch: one pointer orbits (shift or right button pans), two pinch and pan.
    const pointers = new Map();
    let gesture = null;
    const pos = e => { const r = canvas.getBoundingClientRect(); return [e.clientX - r.left, e.clientY - r.top]; };
    const pinch = () => {
      const [a, b] = [...pointers.values()];
      return {dist: Math.hypot(a[0] - b[0], a[1] - b[1]) || 1, mid: [(a[0] + b[0]) / 2, (a[1] + b[1]) / 2]};
    };
    function pan(dx, dy) {
      const scale = cam.d / f, w = toWorld(-dx * scale, dy * scale, 0);
      cam.x += w[0]; cam.y += w[1]; cam.z += w[2];
    }
    function onDown(e) {
      if (e.pointerType === 'mouse' && e.button > 2) return;
      canvas.focus({preventScroll: true});
      canvas.setPointerCapture(e.pointerId);
      pointers.set(e.pointerId, pos(e));
      spin = tilt = 0; camAnim = null;
      if (pointers.size === 1) {
        gesture = {start: pos(e), t0: e.timeStamp, moved: false, last: e.timeStamp, touch: e.pointerType !== 'mouse',
          pan: e.button === 2 || e.shiftKey || e.ctrlKey || e.metaKey};
        canvas.style.cursor = 'grabbing';
      } else if (gesture) { gesture.moved = true; gesture.pinch = pinch(); }
    }
    function onMove(e) {
      const p = pos(e);
      if (!pointers.has(e.pointerId)) {
        if (e.pointerType === 'touch') return;
        const h = hit(p[0], p[1], 3);
        if (h !== hover) {
          hover = h; canvas.style.cursor = h >= 0 ? 'pointer' : 'grab';
          if (h >= 0) announce(h);
          render();
        }
        return;
      }
      const prev = pointers.get(e.pointerId), dx = p[0] - prev[0], dy = p[1] - prev[1];
      pointers.set(e.pointerId, p);
      if (!gesture) return;
      if (pointers.size >= 2) {
        const now = pinch();
        if (gesture.pinch) {
          cam.d = limitD(cam.d * gesture.pinch.dist / now.dist);
          pan(now.mid[0] - gesture.pinch.mid[0], now.mid[1] - gesture.pinch.mid[1]);
        }
        gesture.pinch = now;
      } else {
        if (Math.hypot(p[0] - gesture.start[0], p[1] - gesture.start[1]) > 5) gesture.moved = true;
        if (!gesture.moved) return;
        if (gesture.pan) pan(dx, dy);
        else {
          spin = -dx * 0.007; tilt = dy * 0.007;
          cam.yaw += spin; cam.pitch = clamp(cam.pitch + tilt, -PITCH, PITCH);
        }
        gesture.last = e.timeStamp;
      }
      render();
    }
    function onUp(e) {
      if (!pointers.delete(e.pointerId) || !gesture) return;
      if (pointers.size === 1) { gesture.pinch = null; return; }
      if (pointers.size) return;
      const g = gesture;
      gesture = null;
      canvas.style.cursor = hover >= 0 ? 'pointer' : 'grab';
      if (e.type === 'pointerup' && !g.moved && e.timeStamp - g.t0 < 700) {
        spin = tilt = 0;
        const p = pos(e), h = hit(p[0], p[1], g.touch ? 12 : 3);
        if (h >= 0) activate(h);
        return;
      }
      if (reduced || g.pan || e.timeStamp - g.last > 80) spin = tilt = 0;
      if (spin || tilt) schedule();
    }
    function onLeave() { if (hover >= 0 && !gesture) { hover = -1; canvas.style.cursor = 'grab'; render(); } }
    function onWheel(e) {
      e.preventDefault();
      camAnim = null; spin = tilt = 0;
      cam.d = limitD(cam.d * Math.exp(e.deltaY * (e.deltaMode === 1 ? 0.04 : e.deltaMode === 2 ? 0.8 : 0.0015)));
      render();
    }
    const noMenu = e => e.preventDefault();

    canvas.addEventListener('pointerdown', onDown);
    canvas.addEventListener('pointermove', onMove);
    canvas.addEventListener('pointerup', onUp);
    canvas.addEventListener('pointercancel', onUp);
    canvas.addEventListener('pointerleave', onLeave);
    canvas.addEventListener('wheel', onWheel, {passive: false});
    canvas.addEventListener('contextmenu', noMenu);
    canvas.addEventListener('keydown', onKey);
    const resizer = new ResizeObserver(resize);
    resizer.observe(container);
    const retheme = () => { readTheme(); render(); };
    const watcher = new MutationObserver(retheme);
    watcher.observe(document.documentElement, {attributes: true, attributeFilter: ['data-theme', 'class']});
    const scheme = window.matchMedia ? window.matchMedia('(prefers-color-scheme: dark)') : null;
    if (scheme) scheme.addEventListener('change', retheme);

    function update(data, focusId) {
      if (dead) return;
      const previous = new Map(nodes.map(node => [node.id, node.p])), cursorId = cursor >= 0 ? nodes[cursor].id : null;
      const first = !nodes.length;
      byId = new Map();
      nodes = [];
      for (const raw of (data && data.nodes) || []) {
        if (raw == null || raw.id == null || byId.has(String(raw.id))) continue;
        const id = String(raw.id), node = {id, i: nodes.length, data: raw, label: String(raw.label || id).replace(/\s+/g, ' ').trim(),
          adj: [], s: {}, fog: 0};
        byId.set(id, node.i); nodes.push(node);
      }
      edges = [];
      const pairs = [], seen = new Set(), ids = new Set();
      for (const raw of (data && data.edges) || []) {
        const a = byId.get(String(raw && raw.src)), b = byId.get(String(raw && raw.dst));
        if (a === undefined || b === undefined || a === b || (raw.id != null && ids.has(raw.id))) continue;
        if (raw.id != null) ids.add(raw.id);
        edges.push({a, b, rel: String(raw.rel || '').replace(/_/g, ' ')});
        const key = a < b ? a + ',' + b : b + ',' + a;
        if (seen.has(key)) continue;
        seen.add(key); pairs.push(a, b); nodes[a].adj.push(b); nodes[b].adj.push(a);
      }
      for (const node of nodes) {
        const w = Number(node.data.weight);
        node.size = 2.4 + 3 * clamp(Number.isFinite(w) ? w : 0.5, 0, 1) + Math.min(2.5, Math.log2(1 + node.adj.length) * 0.7);
        node.rank = (Number.isFinite(w) ? w : 0.5) + 0.25 * Math.log2(1 + node.adj.length);
      }
      if (memo.size > 4000) for (const id of [...memo.keys()]) if (!byId.has(id)) memo.delete(id);
      layout(nodes, pairs, nodes.map(node => node.adj), memo);
      for (const node of nodes) {
        const old = previous.get(node.id) || previous.get((nodes[node.adj.find(j => previous.has(nodes[j].id))] || {}).id);
        node.from = old ? old.slice() : node.to.slice();
        node.p = (reduced || first ? node.to : node.from).slice();
      }
      posAnim = reduced || first ? null : {t0: performance.now(), dur: 650};
      readTheme();

      center = [0, 0, 0];
      for (const node of nodes) for (let d = 0; d < 3; d++) center[d] += node.to[d] / Math.max(1, nodes.length);
      radius = K;
      let low = Infinity;
      for (const node of nodes) {
        radius = Math.max(radius, Math.hypot(node.to[0] - center[0], node.to[1] - center[1], node.to[2] - center[2]));
        low = Math.min(low, node.to[1]);
      }
      floorY = (nodes.length ? low : 0) - K;
      fitD = radius / Math.sin(FOV / 2) * 1.08;

      const key = focusId == null ? undefined : byId.get(String(focusId));
      focus = key === undefined ? -1 : key;
      cursor = cursorId !== null && byId.has(cursorId) ? byId.get(cursorId) : -1;
      hover = -1;
      if (first) Object.assign(cam, {x: center[0], y: center[1], z: center[2], d: fitD * 1.6});
      if (focus >= 0) {
        const p = nodes[focus].to;
        flyTo({x: p[0], y: p[1], z: p[2], d: first ? fitD * 0.6 : clamp(cam.d, K * 3, fitD * 0.6)}, 800);
        announce(focus);
      } else {
        flyTo({x: center[0], y: center[1], z: center[2], d: fitD}, 800);
        live.textContent = `${nodes.length} memories`;
      }
      schedule();
    }

    function reset() {
      if (dead) return;
      flyTo({x: center[0], y: center[1], z: center[2], d: fitD, yaw: 0.6, pitch: 0.32}, 700);
    }
    function zoom(factor) {
      if (dead || !(factor > 0)) return;
      const to = camAnim ? camAnim.to : {};
      flyTo(Object.assign({}, to, {d: limitD((to.d !== undefined ? to.d : cam.d) / factor)}), 300);
    }
    function destroy() {
      if (dead) return;
      dead = true;
      if (raf) cancelAnimationFrame(raf);
      raf = 0;
      resizer.disconnect(); watcher.disconnect();
      if (scheme) scheme.removeEventListener('change', retheme);
      canvas.remove(); live.remove();
      nodes = []; edges = []; memo.clear(); widths.clear();
    }

    readTheme();
    resize();
    return {update, reset, zoom, destroy};
  };
})();
