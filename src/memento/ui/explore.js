// Optional 3D memory explorer: a dependency-free Canvas 2D renderer with its own perspective camera.
// Orbit uses a target and distance. Fly uses an eye position and free look.
// Memory positions are stable within an exploration. Only recorded links are drawn.
// Library group counts remain on a readable grid, separate from memory coordinates.
(function () {
  'use strict';
  const FOV = 50 * Math.PI / 180, K = 26, PITCH = 1.35, LABEL_CHARS = 34, HUBS = 8;
  const LINKED_POSE = {yaw: 0.26, pitch: 0.2}, FLAT_POSE = {yaw: 0, pitch: 0}, GRID_MAX = 30;
  const clamp = (v, lo, hi) => Math.max(lo, Math.min(hi, v));
  const ease = t => t < 0.5 ? 4 * t * t * t : 1 - Math.pow(-2 * t + 2, 3) / 2;
  const angle = a => Math.atan2(Math.sin(a), Math.cos(a));
  const finite = v => v !== null && v !== '' && Number.isFinite(Number(v));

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
  const luma = c => (0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]) / 255;
  const clip = (text, n) => text.length > n ? text.slice(0, n - 1).trimEnd() + '…' : text;

  // Symmetric 3x3 eigen decomposition (Jacobi sweeps); used to turn a fresh layout so its widest spread faces the viewer.
  function eigen3(m) {
    const a = m.map(r => r.slice()), v = [[1, 0, 0], [0, 1, 0], [0, 0, 1]];
    for (let sweep = 0; sweep < 16; sweep++) {
      for (const [p, q] of [[0, 1], [0, 2], [1, 2]]) {
        if (Math.abs(a[p][q]) < 1e-12) continue;
        const theta = (a[q][q] - a[p][p]) / (2 * a[p][q]);
        const t = (theta >= 0 ? 1 : -1) / (Math.abs(theta) + Math.sqrt(theta * theta + 1)), c = 1 / Math.sqrt(t * t + 1), s = t * c;
        for (let k = 0; k < 3; k++) { const x = a[k][p], y = a[k][q]; a[k][p] = c * x - s * y; a[k][q] = s * x + c * y; }
        for (let k = 0; k < 3; k++) { const x = a[p][k], y = a[q][k]; a[p][k] = c * x - s * y; a[q][k] = s * x + c * y; }
        for (let k = 0; k < 3; k++) { const x = v[k][p], y = v[k][q]; v[k][p] = c * x - s * y; v[k][q] = s * x + c * y; }
      }
    }
    return [0, 1, 2].map(i => ({value: a[i][i], vec: [v[0][i], v[1][i], v[2][i]]})).sort((x, y) => y.value - x.value);
  }
  // Principal axes: widest spread along the screen's long side, the next along the short side, the thinnest into depth.
  // A mild stretch (at most 1.6x) brings the spread closer to the viewport's shape; links stay straight lines between the same nodes.
  function orient(P, n, aspect) {
    const c = [0, 0, 0];
    for (let i = 0; i < n * 3; i++) c[i % 3] += P[i] / n;
    const m = [[0, 0, 0], [0, 0, 0], [0, 0, 0]];
    for (let i = 0; i < n; i++) {
      const d = [P[i * 3] - c[0], P[i * 3 + 1] - c[1], P[i * 3 + 2] - c[2]];
      for (let r = 0; r < 3; r++) for (let s = 0; s < 3; s++) m[r][s] += d[r] * d[s] / n;
    }
    const [e1, e2, e3] = eigen3(m), wide = aspect >= 1, want = clamp(wide ? aspect : 1 / aspect, 1, 2.4);
    let lo = [Infinity, Infinity], hi = [-Infinity, -Infinity];
    for (let i = 0; i < n; i++) {
      const d = [P[i * 3] - c[0], P[i * 3 + 1] - c[1], P[i * 3 + 2] - c[2]], dot = e => d[0] * e[0] + d[1] * e[1] + d[2] * e[2];
      P[i * 3] = dot(e1.vec); P[i * 3 + 1] = dot(e2.vec); P[i * 3 + 2] = dot(e3.vec);
      for (let k = 0; k < 2; k++) { lo[k] = Math.min(lo[k], P[i * 3 + k]); hi[k] = Math.max(hi[k], P[i * 3 + k]); }
    }
    const have = (hi[0] - lo[0]) / Math.max(hi[1] - lo[1], 1e-6), g = have < want ? Math.min(1.6, Math.sqrt(want / have)) : 1;
    for (let i = 0; i < n; i++) {
      const long = P[i * 3] * g, short = P[i * 3 + 1] / g;
      P[i * 3] = wide ? long : short; P[i * 3 + 1] = wide ? short : long;
    }
  }

  // Fruchterman-Reingold in 3D, seeded from ids. Known nodes stay pinned; new ones start beside a placed neighbour and relax.
  // Better-connected nodes repel harder, so a hub keeps clear space around its neighbours.
  function layout(list, pairs, adj, memo, aspect) {
    const n = list.length, P = new Float64Array(n * 3), F = new Float64Array(n * 3), placed = new Uint8Array(n);
    const mass = Float64Array.from(adj, a => 1 + 0.32 * Math.sqrt(a.length));
    // A link to a leaf (a memory whose only link it is) gets a seeded length, so a hub's many leaves fill a ball with a core
    // and an outer edge instead of one equal-radius shell. Radius and depth inside a cluster are id-seeded spread, not meaning.
    // The spread ramps in past 8 leaves, so small clusters keep their shape; the floor keeps leaves clear of the hub.
    const rest = new Float64Array(pairs.length / 2).fill(K), leaves = Uint32Array.from(adj, a => a.reduce((c, j) => c + (adj[j].length === 1), 0));
    for (let p = 0; p < pairs.length; p += 2) {
      const a = pairs[p], b = pairs[p + 1], leaf = adj[a].length === 1 ? a : adj[b].length === 1 ? b : -1;
      if (leaf < 0 || adj[a].length + adj[b].length === 2) continue;
      const hub = leaf === a ? b : a, ramp = clamp((leaves[hub] - 8) / 20, 0, 1), s3 = 0.125 + 0.875 * seeded(hash(list[leaf].id) ^ 0x9e3779b9)();
      rest[p / 2] = K * (1 + ramp * (Math.pow(s3, 2 / 3) - 1));
    }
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
    const warm = known > n / 2, iterations = warm ? 90 : 280;
    let t = warm ? K * 0.6 : K * 1.6;
    const cool = Math.pow(0.03, 1 / iterations), K2 = K * K;
    for (let it = 0; it < iterations; it++) {
      F.fill(0);
      for (let i = 0; i < n; i++) {
        const ix = i * 3;
        for (let j = i + 1; j < n; j++) {
          const jx = j * 3, dx = P[ix] - P[jx], dy = P[ix + 1] - P[jx + 1], dz = P[ix + 2] - P[jx + 2];
          const f = K2 * mass[i] * mass[j] / Math.max(dx * dx + dy * dy + dz * dz, 0.01);
          F[ix] += dx * f; F[ix + 1] += dy * f; F[ix + 2] += dz * f;
          F[jx] -= dx * f; F[jx + 1] -= dy * f; F[jx + 2] -= dz * f;
        }
      }
      for (let p = 0; p < pairs.length; p += 2) {
        const ix = pairs[p] * 3, jx = pairs[p + 1] * 3;
        const dx = P[ix] - P[jx], dy = P[ix + 1] - P[jx + 1], dz = P[ix + 2] - P[jx + 2];
        const f = Math.sqrt(dx * dx + dy * dy + dz * dz) / rest[p / 2];
        F[ix] -= dx * f; F[ix + 1] -= dy * f; F[ix + 2] -= dz * f;
        F[jx] += dx * f; F[jx + 1] += dy * f; F[jx + 2] += dz * f;
      }
      for (let i = 0; i < n; i++) {
        const ix = i * 3;
        // Gravity grows past the cloud's natural radius, so small separate clusters stay in view instead of drifting off.
        const reach = (P[ix] * P[ix] + P[ix + 1] * P[ix + 1] + P[ix + 2] * P[ix + 2]) / (spread * spread);
        for (let d = 0; d < 3; d++) F[ix + d] -= P[ix + d] * 0.04 * mass[i] * Math.max(1, reach);
        if (placed[i] === 1) continue;
        const len = Math.hypot(F[ix], F[ix + 1], F[ix + 2]) || 1, step = Math.min(len, t) / len;
        for (let d = 0; d < 3; d++) P[ix + d] += F[ix + d] * step;
      }
      t *= cool;
    }
    if (!known) orient(P, n, aspect);
    list.forEach((node, i) => { const p = [P[i * 3], P[i * 3 + 1], P[i * 3 + 2]]; memo.set(node.id, p); node.to = p; });
  }
  // Memories without a link in view sit in a quiet belt around the linked cloud: present, clearly apart, never inside it.
  // Each place comes from the memory's id (angle, ring, height), so it does not depend on which memories arrive with it;
  // the belt has real depth and widens with the number of unlinked memories instead of crowding one flat ring.
  function orbit(list, memo) {
    const lone = list.filter(node => !node.adj.length && !memo.has(node.id)), linked = list.filter(node => node.adj.length);
    if (!lone.length) return;
    let ex = K, ey = K, ez = K, zc = 0;
    for (const node of linked) zc += node.to[2] / linked.length;
    for (const node of linked) { ex = Math.max(ex, Math.abs(node.to[0])); ey = Math.max(ey, Math.abs(node.to[1])); ez = Math.max(ez, Math.abs(node.to[2] - zc)); }
    const rings = Math.max(1, Math.ceil((list.length - linked.length) * K * 1.6 / (Math.PI * (ex + ey + 2 * K))));
    for (const node of lone) {
      const rnd = seeded(hash(node.id) ^ 0x5bd1e995), a = rnd() * 2 * Math.PI, grow = 1.12 + 0.12 * rings * rnd();
      node.to = [Math.cos(a) * (ex * grow + K), Math.sin(a) * (ey * grow + K), zc + (rnd() * 2 - 1) * (ez * 0.7 + K)];
      memo.set(node.id, node.to);
    }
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
    const cam = {x: 0, y: 0, z: 0, d: 400, yaw: LINKED_POSE.yaw, pitch: LINKED_POSE.pitch};
    let nodes = [], edges = [], byId = new Map(), focus = -1, hover = -1, cursor = -1, flat = false, pose = LINKED_POSE;
    let grid = false, cellW = 200;
    let flying = false, lastStep = 0;
    const keys = new Set();
    const orbitLabel = canvas.getAttribute('aria-label');
    const date = new Intl.DateTimeFormat(undefined, {dateStyle:'medium'});
    let W = 0, H = 0, f = 1, fitD = 400, home = {x: 0, y: 0, z: 0}, center = [0, 0, 0], fitted = false, aim = -1, labelHits = [];
    let theme = null, posAnim = null, camAnim = null, spin = 0, tilt = 0, raf = 0, dead = false;

    // Deep midnight with teal links and coral selection in dark; paper and ink with the same accents in light.
    // The page's --accent and --coral tokens win when present so the canvas matches the chrome around it.
    function readTheme() {
      const s = getComputedStyle(container), v = (name, fb) => parse(s.getPropertyValue(name), fb);
      const dark = luma(v('--bg', [247, 247, 245])) < 0.5;
      theme = dark ? {
        dark, bgEdge: [5, 6, 20], bgMid: [16, 18, 50], halo: [7, 8, 26], text: [236, 240, 252], muted: [146, 156, 192],
        link: v('--accent', [56, 201, 194]), coral: v('--coral', [255, 107, 74]), plate: [14, 17, 40], plateLine: [44, 52, 88]
      } : {
        dark, bgEdge: [232, 236, 243], bgMid: [253, 253, 251], halo: [252, 252, 250], text: [18, 22, 44], muted: [84, 94, 124],
        link: v('--accent', [13, 138, 136]), coral: v('--coral', [227, 79, 48]), plate: [255, 255, 255], plateLine: [214, 221, 233]
      };
      theme.font = s.fontFamily || 'system-ui, sans-serif';
      for (const node of nodes) tint(node);
      widths.clear();
    }
    // The fill keeps the hue the legend promises; on midnight it is only lifted so it glows rather than sinks.
    function tint(node) {
      const c = parse(colorOf(node.data), theme.muted);
      node.color = theme.dark ? mix(c, [255, 255, 255], luma(c) < 0.45 ? 0.2 : 0.08) : c;
    }

    function resize() {
      const rect = container.getBoundingClientRect(), dpr = Math.min(2, window.devicePixelRatio || 1);
      const w = Math.round(rect.width), h = Math.round(rect.height), changed = w !== W || h !== H;
      W = w; H = h;
      canvas.width = Math.max(1, Math.round(W * dpr)); canvas.height = Math.max(1, Math.round(H * dpr));
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      f = Math.min(W, H) / 2 / Math.tan(FOV / 2);
      if (changed && nodes.length && W > 2 && H > 2) {
        if (flat) { arrange(); for (const node of nodes) node.p = node.to.slice(); posAnim = null; }
        frame0();
        if (fitted) { camAnim = null; Object.assign(cam, home, {d: fitD}, pose); }
        else if (aim >= 0 && aim < nodes.length) { camAnim = null; const p = nodes[aim].to; Object.assign(cam, {x: p[0], y: p[1], z: p[2], d: fitAround(p)}); }
      }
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

    // Overlay-aware margins: the status pill sits top-left and the zoom tools bottom-right inside this container.
    function margins() {
      const small = W < 560, m = flat ? {l: 12, r: small ? 56 : 64, t: small ? 48 : 52, b: 12}
        : {l: small ? 40 : 96, r: small ? 64 : 128, t: small ? 56 : 64, b: small ? 28 : 40};
      // A wide floating bar the page reports (such as a legend) reserves its band; small corner controls are covered above.
      for (const [x, y, w, h] of overlays()) {
        if (w < W * 0.4) continue;
        if (y + h / 2 > H / 2) m.b = Math.max(m.b, H - y + 8); else m.t = Math.max(m.t, y + h + 8);
      }
      return m;
    }
    function overlays() { try { return options.overlayBoxes?.() || []; } catch { return []; } }
    // Frame the home pose to the viewport rectangle (not a bounding sphere): centre on the projected box,
    // then pull back just far enough that every node, with its drawn radius, clears the margins on each side.
    function frame0() {
      if (!nodes.length) return;
      center = [0, 0, 0];
      for (const node of nodes) for (let d = 0; d < 3; d++) center[d] += node.to[d] / nodes.length;
      const {yaw, pitch} = pose, cy = Math.cos(yaw), sy = Math.sin(yaw), cp = Math.cos(pitch), sp = Math.sin(pitch);
      const right = [cy, 0, -sy], up = [-sy * sp, cp, -cy * sp], back = [sy * cp, sp, cy * cp];
      const dot = (a, b) => a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
      if (flat) {
        // The flat arrangement is already laid out in screen pixels at distance 1000 inside the margins.
        home = {x: 0, y: 0, z: 0}; fitD = 1000; scaleSizes();
        return;
      }
      if (W < 3 || H < 3) {
        let r = K;
        for (const node of nodes) r = Math.max(r, Math.hypot(node.to[0] - center[0], node.to[1] - center[1], node.to[2] - center[2]));
        home = {x: center[0], y: center[1], z: center[2]}; fitD = r / Math.sin(FOV / 2) * 1.08; scaleSizes();
        return;
      }
      const m = margins();
      let x0 = Infinity, x1 = -Infinity, y0 = Infinity, y1 = -Infinity;
      for (const node of nodes) {
        const x = dot(node.to, right), y = dot(node.to, up);
        x0 = Math.min(x0, x); x1 = Math.max(x1, x); y0 = Math.min(y0, y); y1 = Math.max(y1, y);
      }
      // Shift the centre so the unequal margins are balanced at the fitted distance (screen offset of the usable area).
      const ox = (m.l - m.r) / 2, oy = (m.t - m.b) / 2, cxw = (x0 + x1) / 2, cyw = (y0 + y1) / 2, cz = dot(center, back);
      const target = [0, 1, 2].map(d => right[d] * cxw + up[d] * cyw + back[d] * cz);
      const hx = (W - m.l - m.r) / 2, hy = (H - m.t - m.b) / 2;
      let d = K * 2;
      for (const node of nodes) {
        const rel = [node.to[0] - target[0], node.to[1] - target[1], node.to[2] - target[2]];
        const zc = dot(rel, back), px = node.px || 6;
        // Drawn radius is fixed in pixels at the home distance, so it is reserved from the usable half-extent.
        d = Math.max(d, zc + f * Math.abs(dot(rel, right)) / Math.max(20, hx - px), zc + f * Math.abs(dot(rel, up)) / Math.max(20, hy - px));
      }
      fitD = d;
      // Moving the target by -offset*d/f slides the whole picture by +offset pixels on screen.
      const sx = -ox * d / f, sy2 = oy * d / f;
      home = {x: target[0] + right[0] * sx + up[0] * sy2, y: target[1] + right[1] * sx + up[1] * sy2, z: target[2] + right[2] * sx + up[2] * sy2};
      scaleSizes();
    }
    // Distance at which every node stays in view with the camera aimed at one memory (capped so a far outlier cannot shrink the view to dust).
    function fitAround(p) {
      if (W < 3 || H < 3) return fitD * 0.6;
      const {yaw, pitch} = cam, cy = Math.cos(yaw), sy = Math.sin(yaw), cp = Math.cos(pitch), sp = Math.sin(pitch);
      const right = [cy, 0, -sy], up = [-sy * sp, cp, -cy * sp], back = [sy * cp, sp, cy * cp], m = margins();
      const dot = (a, b) => a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
      let d = K * 3;
      for (const node of nodes) {
        const rel = [node.to[0] - p[0], node.to[1] - p[1], node.to[2] - p[2]], x = dot(rel, right), y = dot(rel, up), zc = dot(rel, back);
        const hx = (x > 0 ? W / 2 - m.r : W / 2 - m.l) - (node.px || 6), hy = (y > 0 ? H / 2 - m.t : H / 2 - m.b) - (node.px || 6);
        d = Math.max(d, zc + f * Math.abs(x) / Math.max(20, hx), zc + f * Math.abs(y) / Math.max(20, hy));
      }
      return Math.min(d, fitD * 1.6);
    }
    // Node sizes are chosen in pixels at the home distance and converted to world units, so perspective still works when zooming.
    function scaleSizes() {
      const scale = flat || nodes.length < 24 ? 1 : clamp(Math.min(W,H) / 690, 0.55, 1);
      for (const node of nodes) node.size = node.px * scale * fitD / f;
    }

    function schedule() { if (!raf && !dead) raf = requestAnimationFrame(frame); }
    // In flight cam.xyz is the eye itself (d = 0), so looking around
    // changes orientation without swinging the eye around an outside target.
    function eyeAt(point, distance) {
      const offset = toWorld(0, 0, distance);
      return {x: point[0]+offset[0], y: point[1]+offset[1], z: point[2]+offset[2], d: 0};
    }
    function setFlight(enabled) {
      if (dead || enabled === flying || !nodes.length || flat) return;
      if (!enabled) return reset();
      flying = true;
      // Aim at a real landmark. The centroid can be empty between distant groups.
      const anchor = focus >= 0 ? nodes[focus] : nodes.reduce((a, b) => {
        const score = n => n.s.ok ? Math.hypot(n.s.x - W/2, n.s.y - H/2) / (n.hub ? 2 : 1) : Infinity;
        return score(a) <= score(b) ? a : b;
      });
      const target = anchor.p;
      Object.assign(cam, eyeAt([cam.x, cam.y, cam.z], cam.d));
      moved();
      hover = cursor = -1;
      canvas.setAttribute('aria-label', 'Fly through memories. Drag to look, scroll or use WASD to move. Escape returns to orbit.');
      canvas.focus({preventScroll:true});
      options.onFlight?.(true);
      flyTo(eyeAt(target, fitD * 0.48), 760);
    }
    function stopFlight() {
      keys.clear();
      if (!flying) return;
      flying = false;
      canvas.setAttribute('aria-label', orbitLabel);
      options.onFlight?.(false);
    }
    function travel(right, up, forward) {
      camAnim = null;
      hover = cursor = -1;
      const delta = toWorld(right, up, -forward);
      cam.x += delta[0]; cam.y += delta[1]; cam.z += delta[2];
    }
    function steer(step) {
      const x = Number(keys.has('d')) - Number(keys.has('a'));
      const z = Number(keys.has('w')) - Number(keys.has('s'));
      const speed = step / (Math.hypot(x, z) || 1);
      travel(x * speed, 0, z * speed);
    }
    function frame(now) {
      raf = 0;
      let active = false;
      if (keys.size) {
        const step = Math.min(0.05, Math.max(0, (now - lastStep) / 1000)) * fitD * 0.38;
        lastStep = now;
        steer(step);
        active = true;
      }
      if (posAnim) {
        const e = ease(Math.min(1, (now - posAnim.t0) / posAnim.dur));
        for (const node of nodes) for (let d = 0; d < 3; d++) node.p[d] = node.from[d] + (node.to[d] - node.from[d]) * e;
        if (e >= 1) posAnim = null; else active = true;
      }
      if (camAnim) {
        const e = ease(Math.min(1, (now - camAnim.t0) / camAnim.dur));
        for (const key in camAnim.to) cam[key] = camAnim.from[key] + (camAnim.to[key] - camAnim.from[key]) * e;
        if (e >= 1) { Object.assign(cam, camAnim.to); camAnim = null; } else active = true;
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
    const moved = () => { fitted = false; aim = -1; };

    function render() {
      if (!theme || W < 2 || H < 2) return;
      const t = theme;
      ctx.globalCompositeOperation = 'source-over';
      ctx.clearRect(0, 0, W, H);
      const bg = ctx.createRadialGradient(W / 2, H * 0.42, 0, W / 2, H * 0.42, Math.hypot(W, H) * 0.62);
      bg.addColorStop(0, rgba(t.bgMid)); bg.addColorStop(1, rgba(t.bgEdge));
      ctx.fillStyle = bg; ctx.fillRect(0, 0, W, H);
      labelHits = [];
      if (!nodes.length) return;
      const q = {};
      // A soft teal haze behind the cluster's heart anchors the composition and moves with it; it is not data.
      project(center, q);
      if (q.ok) {
        const R = Math.max(W, H) * 0.42, haze = ctx.createRadialGradient(q.x, q.y, 0, q.x, q.y, R);
        haze.addColorStop(0, rgba(t.link, t.dark ? 0.1 : 0.06)); haze.addColorStop(1, rgba(t.link, 0));
        ctx.fillStyle = haze; ctx.fillRect(0, 0, W, H);
      }
      let near = Infinity, far = -Infinity;
      const maxR = flat ? 72 : flying ? 48 : 34;
      for (const node of nodes) {
        const s = project(node.p, node.s);
        if (!s.ok) continue;
        s.r = clamp(node.size * f / s.depth, 1.5, maxR);
        near = Math.min(near, s.depth); far = Math.max(far, s.depth);
      }
      const span = Math.max(far - near, 1), lit = hover >= 0 ? hover : focus;
      const ring = lit >= 0 ? new Set(nodes[lit].adj).add(lit) : null;
      // Hovering isolates a memory's neighbourhood strongly; the selected memory only softens the rest, so a path stays readable.
      const dim = ring ? (hover >= 0 ? 0.35 : 0.18) : 0;
      for (const node of nodes) node.fog = node.s.ok ? (flat ? 0.25 : 0.6) * (node.s.depth - near) / span + (ring && !ring.has(node.i) ? dim : 0) : 1;

      // Links: a faint wide glow and a fine bright core, additive on midnight so crossings read as light, not mud.
      // The lit node's links switch to coral with arrowheads that show the recorded direction.
      ctx.lineCap = 'round';
      const hot = [], cool = [];
      for (const edge of edges) {
        const a = nodes[edge.a].s, b = nodes[edge.b].s;
        if (!a.ok || !b.ok) continue;
        if (lit >= 0 && (edge.a === lit || edge.b === lit)) hot.push(edge); else cool.push(edge);
      }
      if (t.dark) ctx.globalCompositeOperation = 'lighter';
      const strength = Math.min(1, 1.6 / Math.sqrt(Math.max(1, cool.length / 60)));
      for (const pass of [0, 1]) {
        for (const edge of cool) {
          const A = nodes[edge.a], B = nodes[edge.b], a = A.s, b = B.s;
          const near01 = 1 - clamp((A.fog + B.fog) / 2, 0, 1), dim = ring ? (hover >= 0 ? 0.35 : 0.6) : 1;
          const alpha = (t.dark ? (pass ? 0.16 + 0.5 * near01 : 0.05 + 0.08 * near01) : (pass ? 0.18 + 0.45 * near01 : 0.04 + 0.05 * near01)) * strength * dim;
          ctx.strokeStyle = rgba(t.link, alpha);
          ctx.lineWidth = pass ? 0.7 + 0.8 * near01 : 3 + 3 * near01;
          ctx.beginPath(); ctx.moveTo(a.x, a.y); ctx.lineTo(b.x, b.y); ctx.stroke();
        }
      }
      for (const pass of [0, 1]) {
        ctx.strokeStyle = rgba(t.coral, pass ? 0.95 : (t.dark ? 0.22 : 0.14));
        ctx.lineWidth = pass ? 1.8 : 6;
        for (const edge of hot) {
          const a = nodes[edge.a].s, b = nodes[edge.b].s;
          ctx.beginPath(); ctx.moveTo(a.x, a.y); ctx.lineTo(b.x, b.y); ctx.stroke();
        }
      }
      ctx.globalCompositeOperation = 'source-over';
      // In a small set (a path, a short neighbourhood) every link shows its recorded direction.
      if (edges.length <= 60) {
        ctx.fillStyle = rgba(t.link, t.dark ? 0.75 : 0.85);
        for (const edge of cool) arrow(nodes[edge.a].s, nodes[edge.b].s, 7);
      }
      ctx.fillStyle = rgba(t.coral, 0.95);
      for (const edge of hot) arrow(nodes[edge.a].s, nodes[edge.b].s, 9);

      // Nodes back to front, shaded as spheres and fogged toward the background with depth.
      // The focus, cursor and hovered node draw last so nothing nearer can hide the subject; hit testing uses the same order.
      const order = nodes.filter(node => node.s.ok).sort((a, b) => lift(a) - lift(b) || b.s.depth - a.s.depth);
      const shade = t.dark ? [4, 5, 18] : [30, 36, 60];
      for (const node of order) {
        const {x, y, r} = node.s, fog = Math.min(node.fog, 0.8), c = mix(node.color, t.bgMid, fog);
        if ((node.hub || flat || node.i === focus) && r > 5) {
          // Hubs and groups carry a halo in their own hue; the selected memory's halo is coral.
          const glowC = node.i === focus ? t.coral : c, R = r * (flat ? 1.9 : 2.5);
          const g = ctx.createRadialGradient(x, y, r * 0.6, x, y, R);
          g.addColorStop(0, rgba(glowC, (t.dark ? 0.42 : 0.22) * (1 - fog)));
          g.addColorStop(1, rgba(glowC, 0));
          if (t.dark) ctx.globalCompositeOperation = 'lighter';
          ctx.fillStyle = g; ctx.beginPath(); ctx.arc(x, y, R, 0, 2 * Math.PI); ctx.fill();
          ctx.globalCompositeOperation = 'source-over';
        }
        const g = ctx.createRadialGradient(x - r * 0.35, y - r * 0.42, r * 0.08, x, y, r);
        g.addColorStop(0, rgba(mix(c, [255, 255, 255], t.dark ? 0.55 : 0.45)));
        g.addColorStop(0.55, rgba(c));
        g.addColorStop(1, rgba(mix(c, shade, 0.38)));
        ctx.fillStyle = g;
        ctx.beginPath(); ctx.arc(x, y, r, 0, 2 * Math.PI); ctx.fill();
        if ((node.hub || flat) && r > 5) {
          ctx.strokeStyle = rgba(t.dark ? [255, 255, 255] : shade, (t.dark ? 0.28 : 0.18) * (1 - fog)); ctx.lineWidth = 1;
          ctx.beginPath(); ctx.arc(x, y, r - 0.5, 0, 2 * Math.PI); ctx.stroke();
        }
        if (node.i === focus || node.i === hover) {
          ctx.strokeStyle = rgba(node.i === focus ? t.coral : t.text, 0.95); ctx.lineWidth = 2;
          ctx.beginPath(); ctx.arc(x, y, r + 3.5, 0, 2 * Math.PI); ctx.stroke();
        }
        if (node.i === cursor) {
          ctx.strokeStyle = rgba(t.text); ctx.lineWidth = 1.5; ctx.setLineDash([3, 3]);
          ctx.beginPath(); ctx.arc(x, y, r + 7, 0, 2 * Math.PI); ctx.stroke(); ctx.setLineDash([]);
        }
      }
      labels(order, hot, ring);
      if (flying && !order.some(({s}) => s.x >= 0 && s.x <= W && s.y >= 0 && s.y <= H)) {
        ctx.save();
        ctx.fillStyle = rgba(t.text);
        ctx.font = '500 14px ' + t.font;
        ctx.textAlign = 'center';
        ctx.fillText('Look around or select Orbit to return', W / 2, H / 2);
        ctx.restore();
      }
    }

    // Arrowhead at the destination's rim, pointing along the recorded direction.
    function arrow(a, b, size) {
      const dx = b.x - a.x, dy = b.y - a.y, len = Math.hypot(dx, dy) || 1;
      if (len < b.r + size + 7) return;
      const ux = dx / len, uy = dy / len, tx = b.x - ux * (b.r + 3), ty = b.y - uy * (b.r + 3), half = size / 2;
      ctx.beginPath(); ctx.moveTo(tx, ty);
      ctx.lineTo(tx - ux * size - uy * half, ty - uy * size + ux * half); ctx.lineTo(tx - ux * size + uy * half, ty - uy * size - ux * half);
      ctx.fill();
    }
    const width = (text, font) => {
      const key = font + '\n' + text;
      if (!widths.has(key)) { ctx.font = font; widths.set(key, ctx.measureText(text).width); }
      return widths.get(key);
    };
    function fitText(text, font, max) {
      if (width(text, font) <= max) return text;
      let lo = 1, hi = text.length;
      while (lo < hi) { const mid = (lo + hi + 1) >> 1; if (width(text.slice(0, mid).trimEnd() + '…', font) <= max) lo = mid; else hi = mid - 1; }
      return text.slice(0, lo).trimEnd() + '…';
    }
    const countText = n => `${n.toLocaleString()} ${n === 1 ? 'memory' : 'memories'}`;
    const fonts = () => {
      const small = W < 560, ff = theme.font;
      return {hub: `600 ${small ? 13 : 14}px ${ff}`, leaf: `${small ? 11.5 : 12.5}px ${ff}`, focus: `600 ${small ? 13.5 : 15}px ${ff}`,
        rel: `500 11px ${ff}`, group: `600 ${small ? 13 : 15}px ${ff}`, count: `500 ${small ? 11.5 : 12.5}px ${ff}`};
    };

    // Collision-safe labels: node discs are obstacles, candidates are tried around each node in a stable priority order
    // so orbiting does not make them flicker. Prioritize hubs, but never force them over another label.
    function flightDetail(node, item, font) {
      if (!flying || node.s.depth >= fitD * 0.36) return;
      const text = [node.data.type, node.day, node.adj.length + (node.adj.length === 1 ? ' link' : ' links')].filter(Boolean).join(' · ');
      item.lines.push({text, font, color: theme.muted});
      item.w = Math.max(item.w, width(text, font) + (item.kind === 'pill' ? 18 : 6));
      item.h = item.kind === 'pill' ? 42 : 34;
    }
    function labels(order, hot, ring) {
      const t = theme, boxes = overlays().slice(), discs = [], out = [], F = fonts();
      for (const node of order) if (node.s.r >= 3) {
        const {x, y, r} = node.s;
        discs.push([x - r - 1, y - r - 1, 2 * r + 2, 2 * r + 2, node.hub || flat]);
      }
      const hits = (x, y, w, h) => b => x < b[0] + b[2] + 3 && x + w + 3 > b[0] && y < b[1] + b[3] + 2 && y + h + 2 > b[1];
      // Hub names may cross a small leaf dot, but never another label, a hub or a page control.
      const free = (x, y, w, h, hub) => x >= 4 && y >= 4 && x + w <= W - 4 && y + h <= H - 4 &&
        !boxes.some(hits(x, y, w, h)) && !discs.some(b => (!hub || b[4]) && hits(x, y, w, h)(b));
      const place = (item, spots, must) => {
        for (const [x, y] of spots) if (free(x, y, item.w, item.h, item.hub)) return keep(item, x, y);
        if (must) {
          // Before overlapping anything, slide the preferred spot up or down by a line or two.
          for (const k of [1, -1, 2, -2]) for (const [x, y] of spots.slice(0, 2)) if (free(x, y + k * (item.h + 3), item.w, item.h)) return keep(item, x, y + k * (item.h + 3));
          const [x, y] = spots[0];
          if (x + item.w > 0 && x < W && y + item.h > 0 && y < H) return keep(item, clamp(x, 4, W - 4 - item.w), clamp(y, 4, H - 4 - item.h));
        }
        return false;
      };
      const keep = (item, x, y) => { item.x = x; item.y = y; boxes.push([x, y, item.w, item.h]); out.push(item); if (item.i >= 0) labelHits.push(item); return true; };
      const around = (s, w, h, centred) => {
        const {x, y, r} = s, d = r * 0.72;
        return centred ? [[x - w / 2, y + r + 6], [x - w / 2, y - r - 6 - h], [x + r + 8, y - h / 2], [x - r - 8 - w, y - h / 2]]
          : [[x + r + 6, y - h / 2], [x - r - 6 - w, y - h / 2], [x - w / 2, y - r - 4 - h], [x - w / 2, y + r + 4],
            [x + d + 4, y - d - h], [x - d - 4 - w, y - d - h], [x + d + 4, y + d], [x - d - 4 - w, y + d]];
      };
      const textLabel = (node, font, maxW, color, kind) => {
        const text = fitText(node.label, font, maxW), w = width(text, font) + (kind === 'pill' ? 18 : 6), h = kind === 'pill' ? 26 : 18;
        return {kind, i: node.i, w, h, lines: [{text, font, color}]};
      };
      const counted = node => node.count !== undefined;

      // The selected, hovered and keyboard-cursor memories first, as a plate with a coral (focus) or quiet border.
      for (const i of new Set([focus, hover, cursor])) {
        if (i < 0 || !nodes[i].s.ok) continue;
        const node = nodes[i], max = Math.min(W * 0.5, 520);
        const item = textLabel(node, F.focus, max, t.text, 'pill');
        item.accent = i === focus;
        flightDetail(node, item, F.count);
        if (counted(node)) {
          const extra = countText(node.count);
          item.lines.push({text: extra, font: F.count, color: t.muted});
          item.w = Math.max(item.w, width(extra, F.count) + 18); item.h = 42;
        }
        place(item, around(node.s, item.w, item.h, flat), true);
      }
      for (const edge of hot.slice(0, 16)) {
        if (!edge.rel) continue;
        // Set 60% of the way out from the lit memory, so relation names fan out instead of piling up at its centre.
        const litS = (hover >= 0 ? nodes[hover] : nodes[focus]).s, a = nodes[edge.a].s, b = nodes[edge.b].s;
        const far = a === litS ? b : a, text = clip(edge.rel, 28), w = width(text, F.rel) + 12, h = 18;
        const mx = litS.x + (far.x - litS.x) * 0.6, my = litS.y + (far.y - litS.y) * 0.6;
        place({kind: 'rel', i: -1, w, h, lines: [{text, font: F.rel, color: mix(t.coral, t.text, t.dark ? 0.3 : 0.15)}]},
          [[mx - w / 2, my - h / 2], [mx - w / 2, my - h - 4], [mx - w / 2, my + 4]], false);
      }
      const taken = new Set([focus, hover, cursor]);
      if (flat) {
        // Group captions: name over count, centred under the orb. The grid reserved room for them, so all are drawn.
        const maxW = Math.max(80, cellW - 14);
        for (const node of order.slice().sort((a, b) => b.px - a.px || a.i - b.i)) {
          if (taken.has(node.i) || (!grid && out.length >= budget())) continue;
          if (!grid && node.s.r < 3) continue;
          const font = grid ? F.group : F.leaf, name = fitText(node.label, font, grid ? maxW : Math.min(240, W * 0.3));
          const lines = [{text: name, font, color: grid ? t.text : mix(t.text, t.muted, 0.3)}];
          let w = width(name, font);
          if (counted(node)) { const c = countText(node.count); lines.push({text: c, font: F.count, color: t.muted}); w = Math.max(w, width(c, F.count)); }
          const item = {kind: 'caption', i: node.i, w: w + 8, h: lines.length * 18 + 2, lines};
          place(item, around(node.s, item.w, item.h, true), !!grid);
        }
        return draw(out);
      }
      const limit = budget();
      const rest = order.filter(node => !taken.has(node.i) && node.s.r > 2.2 &&
        node.s.x >= 0 && node.s.x <= W && node.s.y >= 0 && node.s.y <= H)
        .sort((a, b) => (flying ? a.s.depth - b.s.depth : 0) || (b.hub - a.hub) || (ring ? ring.has(b.i) - ring.has(a.i) : 0) || b.rank - a.rank || a.i - b.i);
      for (const node of rest) {
        if (out.length >= limit && !node.hub) break;
        if (ring && !ring.has(node.i) && node.fog > 0.55 && !node.hub) continue;
        const hub = node.hub, inRing = ring && ring.has(node.i);
        const font = hub ? F.hub : F.leaf, chars = hub ? 44 : LABEL_CHARS;
        const color = ring && !inRing ? mix(t.muted, t.bgMid, 0.25) : hub ? t.text : node.fog > 0.45 ? mix(t.muted, t.bgMid, 0.2) : mix(t.text, t.muted, 0.35);
        const nearby = flying && node.s.depth < fitD * 0.36;
        const item = textLabel(node, font, Math.min(W * (nearby ? 0.62 : 0.4), nearby ? 460 : 360), color, 'halo');
        item.hub = hub;
        if (!nearby) item.lines[0].text = clip(item.lines[0].text, chars);
        item.w = width(item.lines[0].text, font) + 6;
        flightDetail(node, item, F.count);
        if (counted(node)) { item.lines.push({text: countText(node.count), font: F.count, color: t.muted}); item.h = 34; item.w = Math.max(item.w, width(countText(node.count), F.count) + 6); }
        // A hub may also slide a line or two up or down beside its orb, still only into free space.
        const spots = around(node.s, item.w, item.h, false);
        if (hub) for (const k of [1, -1, 2, -2]) for (const [x, y] of spots.slice(0, 2)) spots.push([x, y + k * (item.h + 3)]);
        place(item, spots, false);
      }
      draw(out);
    }
    function budget() { return Math.max(12, Math.round(W * H / 24000)); }

    function draw(out) {
      const t = theme;
      ctx.textBaseline = 'middle'; ctx.lineJoin = 'round';
      for (const l of out) {
        if (l.kind === 'pill' || l.kind === 'rel') {
          ctx.fillStyle = rgba(t.plate, l.kind === 'pill' ? 0.94 : 0.88);
          ctx.strokeStyle = l.accent ? rgba(t.coral, 0.85) : rgba(t.plateLine, 0.95); ctx.lineWidth = l.accent ? 1.5 : 1;
          ctx.beginPath();
          ctx.roundRect ? ctx.roundRect(l.x, l.y, l.w, l.h, l.lines.length > 1 ? 10 : l.h / 2) : ctx.rect(l.x, l.y, l.w, l.h);
          ctx.fill(); ctx.stroke();
        }
        const centred = l.kind === 'caption' || l.kind === 'rel', pad = l.kind === 'pill' ? 9 : l.kind === 'rel' ? 6 : 3;
        const lh = l.lines.length > 1 ? (l.kind === 'pill' ? 16 : 16) : l.h;
        const top = l.lines.length > 1 ? l.y + (l.h - lh * l.lines.length) / 2 : l.y;
        l.lines.forEach((line, k) => {
          ctx.font = line.font;
          ctx.textAlign = centred ? 'center' : 'left';
          const x = centred ? l.x + l.w / 2 : l.x + pad, y = top + lh * k + lh / 2 + 0.5;
          if (l.kind === 'halo' || l.kind === 'caption') {
            ctx.strokeStyle = rgba(t.halo, t.dark ? 0.82 : 0.9); ctx.lineWidth = 4;
            ctx.strokeText(line.text, x, y);
          }
          ctx.fillStyle = rgba(line.color); ctx.fillText(line.text, x, y);
        });
      }
      ctx.textAlign = 'left';
    }

    const lift = node => node.i === hover ? 3 : node.i === cursor ? 2 : node.i === focus ? 1 : 0;
    function hit(x, y, slop) {
      let best = null;
      for (const node of nodes) {
        const s = node.s;
        if (s.ok && (s.x - x) ** 2 + (s.y - y) ** 2 <= (s.r + slop) ** 2 &&
          (!best || lift(node) - lift(best) || best.s.depth - s.depth) > 0) best = node;
      }
      if (best) return best.i;
      // A drawn name is part of its memory: pointing at the label selects it too.
      for (let k = labelHits.length - 1; k >= 0; k--) {
        const l = labelHits[k];
        if (x >= l.x - slop && x <= l.x + l.w + slop && y >= l.y - slop && y <= l.y + l.h + slop) return l.i;
      }
      return -1;
    }
    function announce(i, prefix = '') {
      if (i < 0) return;
      const node = nodes[i], extra = node.count !== undefined ? `, ${countText(node.count)}` : '';
      live.textContent = `${prefix}${node.label}, ${node.data.type || 'memory'}${extra}, ${node.adj.length} connection${node.adj.length === 1 ? '' : 's'}`;
    }
    function activate(i) {
      keys.clear();
      focus = i; cursor = i; announce(i, 'Opening ');
      render();
      onSelect(nodes[i].id);
    }
    function frameNode(i) {
      const s = nodes[i].s;
      if (!s.ok || s.x < W * 0.15 || s.x > W * 0.85 || s.y < H * 0.15 || s.y > H * 0.85) {
        moved();
        const p = nodes[i].p;
        flyTo(flying ? eyeAt(p, fitD * 0.28) : {x:p[0], y:p[1], z:p[2]}, 450);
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
      const key = e.key.toLowerCase();
      if (flying && key === 'escape') {
        reset(); e.preventDefault(); e.stopPropagation(); return;
      }
      if (flying && ['w','a','s','d'].includes(key)) {
        e.preventDefault();
        if (!keys.size) lastStep = performance.now();
        keys.add(key);
        if (!e.repeat) steer(fitD * 0.012);
        schedule();
        return;
      }
      const dir = {ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1]}[e.key];
      if (dir && e.shiftKey) {
        spin = tilt = 0; camAnim = null; moved();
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
      const scale = (flying ? fitD * 0.3 : cam.d) / f, w = toWorld(-dx * scale, dy * scale, 0);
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
          moved();
          if (flying) travel(0, 0, Math.log(now.dist / gesture.pinch.dist) * fitD * 0.38);
          else cam.d = limitD(cam.d * gesture.pinch.dist / now.dist);
          pan(now.mid[0] - gesture.pinch.mid[0], now.mid[1] - gesture.pinch.mid[1]);
        }
        gesture.pinch = now;
      } else {
        if (Math.hypot(p[0] - gesture.start[0], p[1] - gesture.start[1]) > 5) gesture.moved = true;
        if (!gesture.moved) return;
        moved();
        if (gesture.pan) pan(dx, dy);
        else {
          hover = -1;
          spin = -dx * 0.007; tilt = dy * 0.007;
          cam.yaw += spin; cam.pitch = clamp(cam.pitch + tilt, -PITCH, PITCH);
          if (flying) spin = tilt = 0;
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
      if (flying || reduced || g.pan || e.timeStamp - g.last > 80) spin = tilt = 0;
      if (spin || tilt) schedule();
    }
    function onLeave() { if (hover >= 0 && !gesture) { hover = -1; canvas.style.cursor = 'grab'; render(); } }
    function onWheel(e) {
      e.preventDefault();
      camAnim = null; spin = tilt = 0; moved();
      const delta = e.deltaY * (e.deltaMode === 1 ? 0.04 : e.deltaMode === 2 ? 0.8 : 0.0015);
      if (flying) travel(0, 0, -clamp(delta, -0.5, 0.5) * fitD * 0.32);
      else cam.d = limitD(cam.d * Math.exp(delta));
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
    canvas.addEventListener('keyup', e => keys.delete(e.key.toLowerCase()));
    canvas.addEventListener('blur', () => keys.clear());
    const resizer = new ResizeObserver(resize);
    resizer.observe(container);
    const retheme = () => { readTheme(); render(); };
    const watcher = new MutationObserver(retheme);
    watcher.observe(document.documentElement, {attributes: true, attributeFilter: ['data-theme', 'class']});
    const scheme = window.matchMedia ? window.matchMedia('(prefers-color-scheme: dark)') : null;
    if (scheme) scheme.addEventListener('change', retheme);

    // A set without links. Up to GRID_MAX orbs get viewport-sized cells (honeycomb rows, biggest counts at the centre)
    // wide enough for each caption; larger sets use a sunflower spiral. Both sit on a shallow dome so orbiting shows depth.
    function arrange() {
      const n = nodes.length, F = fonts(), aspect = W > 2 && H > 2 ? W / H : 1.6;
      const ranked = nodes.slice().sort((a, b) => b.weightN - a.weightN || (a.id < b.id ? -1 : 1));
      const top = ranked[0].weightN || 1;
      grid = n <= GRID_MAX;
      const scale = 1000 / f, w0 = W > 2 ? W : 1200, h0 = H > 2 ? H : 750, m = margins();
      const availW = w0 - m.l - m.r, availH = h0 - m.t - m.b;
      let slots = [], cell = 0, rMax = 0;
      if (grid) {
        const captionH = ranked.some(node => node.count !== undefined) ? 40 : 24;
        const textW = Math.min(240, Math.max(...ranked.map(node => Math.max(width(node.label, F.group), node.count !== undefined ? width(countText(node.count), F.count) : 0))) + 16);
        let best = null;
        for (let cols = 1; cols <= n; cols++) {
          for (const hex of [false, true]) {
            const per = r => hex && r % 2 ? cols - 1 : cols;
            let rows = 0, cap = 0;
            while (cap < n) { cap += Math.max(per(rows), 0); rows++; if (per(rows - 1) <= 0) break; }
            if (cap < n) continue;
            const cw = availW / cols, ch = availH / rows;
            const orb = Math.min((ch - captionH - 14) / 2, cw * 0.36, 64);
            if (orb < 8) continue;
            // Prefer roomy captions, then large orbs, then few empty cells.
            const shape = Math.abs(Math.log(cw / ch / 1.25));
            const score = Math.min(cw / textW, 1.4) * 2 + Math.min(orb, 48) / 40 - shape * 0.9 - (cap - n) * 0.06 + (hex ? 0.05 : 0);
            if (!best || score > best.score) best = {score, cols, rows, cw, ch, orb, hex, per};
          }
        }
        if (!best) {
          const cols = Math.max(1, Math.ceil(Math.sqrt(n * aspect))), rows = Math.ceil(n / cols);
          best = {cols, rows, cw: availW / cols, ch: availH / rows, orb: 8, per: () => cols};
        }
        const all = [];
        for (let r = 0; r < best.rows; r++) {
          const count = best.per(r), y = (r - (best.rows - 1) / 2) * best.ch;
          for (let c = 0; c < count; c++) all.push([(c - (count - 1) / 2) * best.cw, y]);
        }
        // Fill the cells nearest the centre first (measured in cell units so wide screens fill sideways).
        all.sort((a, b) => Math.hypot(a[0] / best.cw, a[1] / best.ch) - Math.hypot(b[0] / best.cw, b[1] / best.ch) || a[1] - b[1] || a[0] - b[0]);
        slots = all.slice(0, n);
        // Re-centre the occupied cells vertically, leaving room for the captions under the bottom row.
        const ys = slots.map(s => s[1]), yMid = (Math.min(...ys) + Math.max(...ys)) / 2;
        const xs = slots.map(s => s[0]), xMid = (Math.min(...xs) + Math.max(...xs)) / 2;
        // Each orb sits above its caption, so the orb is lifted by half a caption within its cell.
        slots = slots.map(([x, y]) => [x - xMid, y - yMid - captionH / 2 + 4]);
        cell = best.cw; rMax = best.orb;
      } else {
        // Sunflower: even spacing with no implied structure, stretched to the viewport's shape.
        const ax = Math.sqrt(clamp(aspect, 0.5, 2.6)), step = Math.sqrt(availW * availH / (n * Math.PI)) * 0.98;
        for (let i = 0; i < n; i++) {
          const rr = step * Math.sqrt(i + 0.5), a = i * 2.399963;
          slots.push([rr * Math.cos(a) * ax, rr * Math.sin(a) / ax]);
        }
        const xs = slots.map(s => Math.abs(s[0])), ys = slots.map(s => Math.abs(s[1]));
        const k = Math.min(availW / 2 / Math.max(...xs, 1), availH / 2 / Math.max(...ys, 1)) * 0.92;
        slots = slots.map(([x, y]) => [x * k, y * k]);
        cell = step * k; rMax = clamp(step * k * 0.3, 4, 18);
      }
      cellW = cell;
      const ox = (m.l - m.r) / 2, oy = (m.t - m.b) / 2;
      slots = slots.map(([x, y]) => [x + ox, y + oy]);
      const rMin = grid ? Math.max(9, rMax * 0.34) : Math.max(2.5, rMax * 0.35);
      const reach = Math.max(...slots.map(([x, y]) => Math.hypot(x / w0, y / h0)), 1e-6);
      ranked.forEach((node, k) => {
        const [x, y] = slots[k];
        node.px = rMin + (rMax - rMin) * Math.sqrt(clamp(node.weightN / top, 0, 1));
        // Screen pixels at distance 1000 become world units; the rim of the dome recedes gently.
        const rho = Math.hypot(x / w0, y / h0) / reach;
        node.to = [x * scale, -y * scale, -rho * rho * 140];
      });
    }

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
        const at = Date.parse(raw.at);
        if (Number.isFinite(at)) node.day = date.format(at);
        if (finite(raw.count) && Number(raw.count) >= 0) node.count = Math.round(Number(raw.count));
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
      const wasFlat = flat;
      flat = nodes.length > 0 && (!!data.grouped || nodes.length === 1);
      if (flat || !nodes.length) stopFlight();
      pose = flat ? FLAT_POSE : LINKED_POSE;
      // Size: by count where the data gives one (area follows the number), otherwise by links and weight.
      const anyCount = nodes.some(node => node.count !== undefined), maxCount = Math.max(1, ...nodes.map(node => node.count || 0));
      const maxDeg = Math.max(0, ...nodes.map(node => node.adj.length));
      const byDegree = nodes.filter(node => node.adj.length >= Math.max(3, maxDeg * 0.3)).sort((a, b) => b.adj.length - a.adj.length || a.i - b.i);
      const hubs = new Set(byDegree.slice(0, HUBS).map(node => node.i));
      for (const node of nodes) {
        const w = Number(node.data.weight), wt = Number.isFinite(w) ? clamp(w, 0, 1) : 0.5, deg = node.adj.length;
        node.hub = hubs.has(node.i);
        node.weightN = anyCount ? (node.count || 0) : wt + deg;
        node.rank = wt + 0.25 * Math.log2(1 + deg) + (anyCount ? Math.sqrt((node.count || 0) / maxCount) : 0);
        const share = maxDeg ? Math.sqrt(deg / maxDeg) : 0;
        // Small sets (a path, a short neighbourhood) get larger nodes so a handful of memories still reads at a glance.
        const boost = clamp(1 + (40 - nodes.length) / 45, 1, 1.75);
        node.px = anyCount ? 5 + 13 * Math.sqrt((node.count || 0) / maxCount)
          : node.hub ? 14 + 12 * share : (3.6 + 2.6 * wt + 3 * share) * boost;
      }
      readTheme();
      if (memo.size > 4000) for (const id of [...memo.keys()]) if (!byId.has(id)) memo.delete(id);
      const room = margins(), aspect = W > 2 && H > 2 ? Math.max(1, W - room.l - room.r) / Math.max(1, H - room.t - room.b) : 1.6;
      if (flat) arrange();
      else if (!edges.length) {
        // With no links there is no central cluster to reserve space for.
        const spread = K * Math.cbrt(nodes.length);
        for (const node of nodes) {
          const rnd = seeded(hash(node.id));
          node.to = memo.get(node.id) || Array.from({length:3}, () => (rnd() * 2 - 1) * spread);
          memo.set(node.id, node.to);
        }
      } else {
        // Group cards use a separate layout. Individual memories occupy the volume.
        const linked = nodes.filter(node => node.adj.length || memo.has(node.id)), at = new Map(linked.map((node, k) => [node.i, k]));
        const sub = [];
        for (let p = 0; p < pairs.length; p++) sub.push(at.get(pairs[p]));
        layout(linked, sub, linked.map(node => node.adj.map(j => at.get(j)).filter(j => j !== undefined)), memo, aspect);
        orbit(nodes, memo);
      }
      const morph = !first && !reduced && wasFlat === flat;
      for (const node of nodes) {
        const old = previous.get(node.id) || previous.get((nodes[node.adj.find(j => previous.has(nodes[j].id))] || {}).id);
        node.from = old && morph ? old.slice() : node.to.slice();
        node.p = (morph ? node.from : node.to).slice();
      }
      posAnim = morph ? {t0: performance.now(), dur: 650} : null;
      frame0();

      const key = focusId == null ? undefined : byId.get(String(focusId));
      focus = key === undefined ? -1 : key;
      cursor = cursorId !== null && byId.has(cursorId) ? byId.get(cursorId) : -1;
      hover = -1;
      // A fresh view frames everything (the focus is always inside that frame); travelling within a view aims at the new focus.
      const fresh = first || wasFlat !== flat;
      if (fresh) Object.assign(cam, home, {d: fitD * 1.25}, pose);
      aim = -1;
      if (flying) {
        moved();
        flyTo(eyeAt(focus >= 0 ? nodes[focus].to : center, fitD * (focus >= 0 ? 0.28 : 0.48)), 550);
      } else if (focus >= 0 && !fresh) {
        const p = nodes[focus].to;
        fitted = false; aim = focus;
        flyTo({x: p[0], y: p[1], z: p[2], d: fitAround(p)}, 800);
      } else {
        fitted = true;
        flyTo(Object.assign({}, home, {d: fitD}, pose), 800);
      }
      if (focus >= 0) announce(focus);
      else {
        const total = anyCount ? nodes.reduce((sum, node) => sum + (node.count || 0), 0) : 0;
        live.textContent = flat && anyCount ? `${nodes.length} groups, ${countText(total)}` : `${nodes.length} memories`;
      }
      schedule();
    }

    function reset() {
      if (dead) return;
      stopFlight();
      hover = cursor = -1;
      fitted = true; aim = -1;
      flyTo(Object.assign({}, home, {d: fitD}, pose), 700);
    }
    function zoom(factor) {
      if (dead || !(factor > 0)) return;
      moved();
      if (flying) {
        travel(0, 0, Math.log(factor) * fitD * 0.2);
        render();
        return;
      }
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
    return {update, reset, zoom, setFlight, destroy};
  };
})();
