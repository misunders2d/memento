'use strict';
// Read-only viewer. All memory text is untrusted: build DOM with text nodes only, never HTML strings.

const TYPES = ['experience', 'knowledge', 'decision', 'media', 'person', 'organization', 'project', 'concept', 'place', 'tool'];
const TYPE_COLORS = ['#ad8bfc', '#599ef8', '#ff7466', '#8ba1b8', '#48cd9b', '#23bfc8', '#f5ac52', '#dfce66', '#be9078', '#ed83bf'];
const colors = new Map();
function css(name) {
  if (!colors.has(name)) colors.set(name, getComputedStyle(document.documentElement).getPropertyValue(name).trim());
  return colors.get(name);
}
matchMedia('(prefers-color-scheme: dark)').addEventListener('change', () => {
  colors.clear();
  map?.refresh();
  if (state.data && state.mode !== 'list') renderData();
});
const $ = id => document.getElementById(id);

const state = {view: 'map', mode: 'list', scope: '', responsibility: '', all: false, data: null, graph: null, renderer: null,
  selected: null, matches: new Set(), focus: new Set(), moved: new Set(), dragging: null, dragged: false,
  conv: 0, cand: 0, candQuery: '', searchQuery: '', searchResults: null, allCandidates: false, totals: {}, sideCollapsed: false, returnFocus: null};
let worker = null;
let map = null;
let layoutRun = 0;
let graphFetch = null;
const GRAPH_TIMEOUT_MS = 45000;
const SEARCH_LIMIT = 100;
const LIST_LIMIT = 1000;

// Each kind of request keeps only its newest response: claim() returns a check that
// turns false once a newer request of the same kind starts, so late replies are dropped.
const latest = {};
const claim = key => { const n = latest[key] = (latest[key] || 0) + 1; return () => latest[key] === n; };

function el(tag, props, ...children) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(props || {})) {
    if (key === 'class') node.className = value;
    else if (key.startsWith('on')) node.addEventListener(key.slice(2), value);
    else node.setAttribute(key, value);
  }
  for (const child of children.flat(Infinity)) {
    if (child !== null && child !== undefined && child !== false) node.append(child instanceof Node ? child : String(child));
  }
  return node;
}

// List rows act like buttons: reachable by Tab and activated with Enter or Space as well as a tap or click.
function row(onActivate, ...children) {
  return el('li', {tabindex: '0', role: 'button', onclick: onActivate,
    onkeydown: event => { if (event.key === 'Enter' || event.key === ' ') { event.preventDefault(); onActivate(); } }}, ...children);
}

const reducedMotion = matchMedia('(prefers-reduced-motion: reduce)');
const motion = duration => reducedMotion.matches ? 0 : duration;

async function api(path, params, signal = AbortSignal.timeout(GRAPH_TIMEOUT_MS)) {
  const url = new URL(path, location.href);
  for (const [key, value] of Object.entries(params || {})) {
    if (value !== '' && value !== null && value !== undefined && value !== false) url.searchParams.set(key, value);
  }
  const response = await fetch(url, {headers: {Accept: 'application/json'}, signal});
  if (!response.ok) {
    const error = new Error((await response.json().catch(() => ({}))).detail || response.statusText);
    error.code = response.status;
    throw error;
  }
  const result = await response.json();
  // Preserve original detail and evidence. Machine-generated filenames do
  // not make useful navigation labels, even on a page of only attachments.
  for (const rows of [result.nodes, result.results, result.links]) {
    if (Array.isArray(rows)) for (const node of rows) if (node?.label) node.label = displayName(node);
  }
  return result;
}

function displayName(node) {
  const label = node.label || '';
  const match = /^([a-f0-9]{32,})(?:\.([a-z0-9]{1,12}))?$/i.exec(label);
  if (!match) return label;
  const ext = (match[2] || '').toUpperCase();
  const name = /^(PNG|JPG|JPEG|WEBP|GIF|HEIC)$/.test(ext) ? ext + ' image' : ext ? ext + ' file' : 'Attachment';
  return node.at ? name + ' · ' + when(node.at) : name;
}
const typeColor = type => TYPE_COLORS[TYPES.indexOf(type)] || css('--muted');
const when = value => value ? new Date(value).toLocaleString(undefined, {dateStyle: 'medium', timeStyle: 'short'}) : '';
const loopColor = loop => loop.deferred ? css('--deferred') : loop.overdue ? css('--overdue') : loop.due_at ? css('--due') : css('--open');
const roleText = role => ({owner: 'For owner', other: 'Other person', unknown: 'Unresolved, no assignee'}[role] || 'Unresolved, no assignee');
const loopText = loop => `${roleText(loop.responsibility)} · ${loop.deferred ? 'deferred' : loop.overdue ? `overdue since ${when(loop.due_at)}` : loop.due_at ? `due ${when(loop.due_at)}` : 'open, no date'}`;
const harness = source => source.split(':').pop();

function nodeColor(node) {
  if (state.view === 'behaviors' && node.behavior) return css(node.behavior === 'explicit_user' ? '--explicit' : '--inferred');
  if (state.view === 'loops' && node.loop) return loopColor(node.loop);
  if ((state.view === 'behaviors' || state.view === 'loops') && !node.focus) return css('--dim');
  return typeColor(node.type);
}

function legend() {
  const keys = state.view === 'behaviors' ? [['You said (explicit)', css('--explicit')], ['Learned (inferred)', css('--inferred')], ['Related', css('--dim')]]
    : state.view === 'loops' ? [['Overdue', css('--overdue')], ['Due', css('--due')], ['No date', css('--open')], ['Deferred', css('--deferred')], ['Related', css('--dim')]]
    : [...new Set(state.data.nodes.map(n => n.type))].sort().map(type => [type, typeColor(type)]);
  $('legend').replaceChildren(...keys.map(([label, color]) => {
    const dot = el('span', {class: 'dot'});
    dot.style.background = color;
    return el('span', {class: 'key'}, dot, label);
  }));
}

function addNode(graph, node, x, y) {
  graph.addNode(node.id, {x, y, label: node.count ? node.label + ' · ' + node.count.toLocaleString() : node.label,
    size: node.count ? 9 + Math.log2(1 + node.count) : 3 + 4 * Math.min(1, node.weight || 0.5),
    color: nodeColor(node), raw: node});
}

function buildGraph(data) {
  const graph = new graphology.Graph({multi: true, type: 'directed'});
  const radius = 10 * Math.sqrt(data.nodes.length + 1);
  if (data.grouped) {
    const cols = Math.ceil(Math.sqrt(data.nodes.length * (narrow.matches ? 0.6 : 1.45)));
    data.nodes.forEach((node, i) => addNode(graph, node, i % cols, -Math.floor(i / cols)));
    return graph;
  }
  for (const node of data.nodes) {
    let seed = 2166136261;
    for (const c of node.id) seed = Math.imul(seed ^ c.charCodeAt(0), 16777619);
    const angle = (seed & 65535) * Math.PI / 32768, distance = radius * Math.sqrt((seed >>> 16) / 65536);
    addNode(graph, node, distance * Math.cos(angle), distance * Math.sin(angle));
  }
  for (const edge of data.edges) addEdge(graph, edge);
  graph.forEachNode(node => graph.setNodeAttribute(node, 'size', graph.getNodeAttribute(node, 'size') + Math.min(11, 1.75 * Math.log2(1 + graph.degree(node)))));
  return graph;
}

function addEdge(graph, edge) {
  if (graph.hasEdge(edge.id) || !graph.hasNode(edge.src) || !graph.hasNode(edge.dst)) return;
  graph.addDirectedEdgeWithKey(edge.id, edge.src, edge.dst, {label: edge.rel, raw: edge,
    color: edge.loop ? css('--edge-loop') : css('--edge'), size: edge.loop ? 2.5 : 1,
    type: graph.order > 2000 ? 'line' : 'arrow'});
}

function layout(graph) {
  const nodes = graph.nodes(), index = new Map(nodes.map((node, i) => [node, i]));
  const edges = new Int32Array(graph.size * 2);
  let i = 0;
  graph.forEachEdge((edge, attributes, source, target) => { edges[i++] = index.get(source); edges[i++] = index.get(target); });
  const run = ++layoutRun;
  worker.onmessage = ({data}) => {
    if (data.run !== run || state.graph !== graph) return;
    nodes.forEach((node, n) => state.moved.has(node) ||
      graph.mergeNodeAttributes(node, {x: data.positions[2 * n], y: data.positions[2 * n + 1]}));
    if (data.done && state.renderer && !state.selected) state.matches.size ? fitMatches() : state.renderer.getCamera().animatedReset({duration: motion(300)});
  };
  worker.postMessage({run, x: nodes.map(node => graph.getNodeAttribute(node, 'x')),
    y: nodes.map(node => graph.getNodeAttribute(node, 'y')), edges});
}

// Both maps draw behind the same floating controls.
function overlayBoxes() {
  const base = $('canvas').getBoundingClientRect();
  const boxes = [];
  for (const id of ['status', 'graph-tools', 'legend', 'flight', 'flight-hint']) {
    const rect = $(id).getBoundingClientRect();
    if (rect.width && rect.height) boxes.push([rect.left-base.left, rect.top-base.top, rect.width, rect.height]);
  }
  return boxes;
}

// Sigma's grid chooses candidate centers, not full text bounds. Reserve
// measured rectangles per frame and prefer labels on the larger hubs.
function mapLabels() {
  const occupied = [], pending = [], circles = [];
  let overlays = [];
  function draw(ctx, data, hover) {
    if (!data.label || (!hover && (occupied.length >= (narrow.matches ? 11 : 26) || data.highlighted))) return;
    const w = ctx.canvas.clientWidth, h = ctx.canvas.clientHeight;
    const large = data.size >= 9 || hover;
    const font = large ? 14 : 12;
    ctx.font = (large ? '600 ' : '500 ') + font + 'px system-ui';
    const chars = Array.from(data.label);
    const max = Math.min(w - 32, hover ? 330 : large ? 176 : 134);
    let text = data.label;
    while (chars.length && ctx.measureText(text).width > max) {
      chars.pop();
      text = chars.join('').trimEnd() + '…';
    }
    if (!chars.length) return;
    const width = Math.ceil(ctx.measureText(text).width) + 14, height = font + 11;
    const x = data.x, y = data.y, r = data.size + 5;
    const below = [x-width/2,y+r], right = [x+r,y-height/2], left = [x-r-width,y-height/2];
    const positions = state.data?.grouped ? [below, right, left] : [right, left, below];
    for (let [a,b] of positions) {
      if (hover) {
        a = Math.max(3,Math.min(w-width-3,a));
        b = Math.max(3,Math.min(h-height-3,b));
      } else if (a<3 || a+width>w-3 || b<3 || b+height>h-3 ||
        overlays.some(([x,y,w,h]) => a<x+w && a+width>x && b<y+h && b+height>y) ||
        (!large && circles.some(([x,y,r]) => a<x+r && a+width>x-r && b<y+r && b+height>y-r)) ||
        occupied.some(([l,t,u,v]) => a<u && a+width>l && b<v && b+height>t)) continue;
      if (!hover) occupied.push([a-5,b-4,a+width+5,b+height+4]);
      ctx.save();
      ctx.beginPath();
      ctx.roundRect(a,b,width,height,6);
      ctx.fillStyle = css(hover ? '--surface' : '--bg');
      ctx.globalAlpha = hover ? 1 : 0.93;
      ctx.fill();
      if (large) { ctx.strokeStyle = hover ? css('--accent') : css('--line'); ctx.stroke(); }
      ctx.globalAlpha = 1;
      ctx.fillStyle = css('--text');
      ctx.textBaseline = 'middle';
      ctx.fillText(text,a+7,b+height/2);
      ctx.restore();
      return;
    }
  }
  return {
    reset() { occupied.length = pending.length = circles.length = 0; },
    label(ctx,data) { pending.push({ctx,data}); },
    finish() {
      overlays = overlayBoxes();
      if (state.graph?.order <= 300 && state.renderer) {
        state.graph.forEachNode((id, attrs) => {
          const {x,y} = state.renderer.graphToViewport(attrs);
          circles.push([x,y,state.renderer.scaleSize(attrs.size)+1]);
        });
      }
      pending.sort((a,b) => b.data.size-a.data.size);
      for (const {ctx,data} of pending) draw(ctx, data, false);
    },
    hover: (c,d) => draw(c,d,true)
  };
}

function render(graph) {
  if (state.renderer) state.renderer.kill();
  state.dragging = null;
  const large = graph.order > 2000;
  const labels = mapLabels();
  const renderer = state.renderer = new Sigma(graph, $('canvas'), {
    renderEdgeLabels: false, zIndex: true, labelColor: {color: css('--text')},
    edgeLabelColor: {color: css('--muted')}, edgeLabelSize: 11, defaultDrawNodeHover: labels.hover,
    defaultDrawNodeLabel: labels.label, labelGridCellSize: 78, labelDensity: 1.4,
    stagePadding: state.data?.grouped ? (narrow.matches ? 52 : 96) : 60,
    labelRenderedSizeThreshold: large ? 12 : 6, hideEdgesOnMove: large,
    nodeReducer: (node, data) => reduceNode(graph, node, data),
    edgeReducer: (edge, data) => reduceEdge(graph, edge, data)});
  renderer.on('beforeRender', labels.reset);
  renderer.on('afterRender', labels.finish);
  renderer.refresh();
  renderer.on('clickNode', ({node}) => { if (!state.dragged) select(node); });
  renderer.on('clickStage', () => { if (!state.dragged) select(null); });
  // Drag a node out of the way. Positions live only in this page; nothing is saved.
  renderer.on('downNode', ({node}) => {
    state.dragging = node; state.dragged = false;
    // Grabbing a node settles the layout, so the frame stays still while dragging.
    worker?.postMessage({stop: true, run: ++layoutRun});
    if (!renderer.getCustomBBox()) renderer.setCustomBBox(renderer.getBBox());
  });
  renderer.getMouseCaptor().on('mousemovebody', event => {
    if (!state.dragging || !graph.hasNode(state.dragging)) return;
    const position = renderer.viewportToGraph(event);
    graph.mergeNodeAttributes(state.dragging, {x: position.x, y: position.y});
    state.moved.add(state.dragging);
    state.dragged = true;
    event.preventSigmaDefault();
    event.original.preventDefault();
    event.original.stopPropagation();
  });
  const drop = () => { state.dragging = null; setTimeout(() => { state.dragged = false; }, 0); };
  renderer.getMouseCaptor().on('mouseup', drop);
  renderer.getMouseCaptor().on('mouseleave', drop);
  // A touch tap also fires downNode but never a mouseup, so end the grab when the finger lifts.
  renderer.getTouchCaptor().on('touchup', drop);
}

function reduceNode(graph, node, data) {
  const result = {...data};
  if (data.raw.count || graph.degree(node) >= 4) result.forceLabel = true;
  const context = (state.view === 'behaviors' || state.view === 'loops') && !data.raw.focus;
  if (context && !(state.selected && graph.hasNode(state.selected) && graph.areNeighbors(node, state.selected))) result.label = '';
  if (state.focus.size && !state.focus.has(node)) Object.assign(result, {color: css('--dim'), label: '', zIndex: 0});
  // Matches outrank neighbours for label space; the label grid still prevents overlapping text.
  if (state.matches.has(node)) Object.assign(result, {zIndex: 2, size: data.size + 2});
  if (state.selected && graph.hasNode(state.selected)) {
    if (node === state.selected) Object.assign(result, {highlighted: true, zIndex: 3});
    else if (!graph.areNeighbors(node, state.selected)) Object.assign(result, {color: css('--dim'), label: '', zIndex: 0});
  }
  return result;
}

function reduceEdge(graph, edge, data) {
  if (state.selected && graph.hasNode(state.selected)) {
    if (!graph.hasExtremity(edge, state.selected)) return {...data, hidden: true};
  } else if (state.focus.size && !(state.focus.has(graph.source(edge)) && state.focus.has(graph.target(edge)))) {
    return {...data, hidden: true};
  }
  return data;
}

// Search keeps the graph for context: matches and their direct neighbours stay in colour, the rest is greyed.
function updateFocus() {
  const graph = state.graph;
  state.focus = new Set();
  if (!graph) return;
  for (const node of state.matches) {
    if (!graph.hasNode(node)) continue;
    state.focus.add(node);
    graph.forEachNeighbor(node, neighbor => state.focus.add(neighbor));
  }
}

function fitMatches() {
  const renderer = state.renderer, points = [...state.matches].map(node => renderer.getNodeDisplayData(node)).filter(Boolean);
  if (!points.length) return;
  const xs = points.map(point => point.x), ys = points.map(point => point.y);
  const [minX, maxX, minY, maxY] = [Math.min(...xs), Math.max(...xs), Math.min(...ys), Math.max(...ys)];
  renderer.getCamera().animate({x: (minX + maxX) / 2, y: (minY + maxY) / 2,
    ratio: Math.min(1, Math.max(0.05, 1.3 * Math.max(maxX - minX, maxY - minY)))}, {duration: motion(400)});
}

function status(text) {
  $('status').textContent = text;
  for (const id of ['zoom-in', 'zoom-out', 'zoom-fit']) $(id).disabled = !state.renderer && !explorer;
}

const count = (n, one, many) => `${n.toLocaleString()} ${n === 1 ? one : many}`;
const ROLE_FILTER = {'': 'assigned', owner: 'for owner', other: 'for other people', unknown: 'unresolved (no assignee)'};

function summary(data) {
  if (data.page || data.path || data.near) {
    const hint = state.mode === 'explore' && !data.grouped && !inFlight ? 'Drag to orbit · select to travel' : '';
    return [describe(data),hint].filter(Boolean).join(' · ');
  }
  const loops = data.loops;
  if (state.view === 'loops') {
    return [`${count(loops.open, 'open loop', 'open loops')} ${ROLE_FILTER[state.responsibility]}`,
      loops.deferred ? `${loops.deferred.toLocaleString()} deferred` : '',
      state.responsibility === '' && loops.unresolved ? `${loops.unresolved.toLocaleString()} unresolved` : '',
      `${count(loops.candidates.total, 'unconfirmed candidate', 'unconfirmed candidates')}`].filter(Boolean).join(' · ');
  }
  const loaded = data.nodes.filter(node => state.view !== 'behaviors' || node.behavior).length;
  const shown = state.graph ? (state.view === 'behaviors' ? loaded : state.graph.order) : Math.min(loaded, LIST_LIMIT);
  const noun = state.view === 'behaviors' ? 'behaviors' : 'memories';
  return `${shown.toLocaleString()} ${noun} shown of ${data.total_nodes.toLocaleString()} memories` +
    (state.view === 'memories' && !state.all ? ' (most important and most recent)' : '');
}

// "Show all" memories and "All candidates" for loops are separate choices sharing one checkbox.
const showAll = () => state.view === 'loops' ? state.allCandidates : (!isMemory() || state.legacy) && state.all;

// A newer view or filter replaces any graph request still in flight.
function abortGraph() {
  if (graphFetch) graphFetch.abort();
  graphFetch = null;
}

function dropRenderer() {
  explorer?.destroy(); explorer = null;
  $('flight').hidden = $('flight-hint').hidden = true;
  if (inFlight) syncFlight(false);
  worker?.postMessage({stop: true, run: ++layoutRun});
  if (state.renderer) state.renderer.kill();
  state.renderer = state.graph = null;
}

// One centred message for loading, failure and empty results, so a blank canvas never stands alone.
function showState(text, retry) {
  const box = $('state');
  box.hidden = !text;
  box.replaceChildren(...(text ? [el('p', {}, text), retry ? el('button', {type: 'button', onclick: loadGraph}, 'Retry') : null].filter(Boolean) : []));
}

// Browse one bounded page or a real neighborhood. Never retain memory text across reloads.
const browse = {kind: 'notes', category:null, month:null, cursors: [], anchor: null, trail: [], picking: false, start: null, end: null};
const scripts = new Map();
let explorer = null, inFlight = false;
function syncFlight(active) {
  inFlight = active;
  $('flight-hint').hidden = !active;
  for (const button of document.querySelectorAll('[data-flight]')) {
    button.setAttribute('aria-pressed', String((button.dataset.flight === 'fly') === active));
  }
  for (const [id, label] of [['zoom-in', active ? 'Move forward' : 'Zoom in'], ['zoom-out', active ? 'Move backward' : 'Zoom out']]) {
    $(id).title = label;
    $(id).setAttribute('aria-label', label);
  }
  if (explorer && state.data) status(summary(state.data));
}
$('flight').addEventListener('click', event => {
  const button = event.target.closest('[data-flight]');
  if (button) explorer?.setFlight(button.dataset.flight === 'fly');
});
function script(name) {
  if (!scripts.has(name)) scripts.set(name, new Promise((resolve, reject) => {
    const tag = el('script', {src: 'static/' + name});
    tag.onload = resolve;
    tag.onerror = () => { scripts.delete(name); tag.remove(); reject(new Error('Unable to load the graph renderer')); };
    document.head.append(tag);
  }));
  return scripts.get(name);
}
async function prepareMode(mode) {
  if (mode === 'explore') await script('explore.js');
  if (mode === 'graph') {
    await script('vendor/graphology.umd.min.js');
    await script('vendor/sigma.min.js');
    worker ??= new Worker('static/layout-worker.js');
  }
}
const isMemory = () => state.view === 'memories';
const onMap = () => state.view === 'map';
function clearJourney() {
  browse.trail = []; browse.anchor = null; browse.start = browse.end = null; browse.picking = false;
}
function toolsForView() {
  $('browse').hidden = !isMemory() || state.legacy;
  $('mode').hidden = !graphView();
  document.querySelector('[data-mode="explore"]').hidden = !isMemory();
  $('graph-view').classList.toggle('spatial', state.mode === 'explore');
  $('graph-view').classList.toggle('listing', state.mode === 'list');
  $('tools-toggle').hidden = document.querySelector('[data-view=map]').hidden = Boolean(state.legacy);
  $('all-control').hidden = onMap() || (isMemory() && !state.legacy);
  $('collection').value = browse.kind;
  $('dates').hidden = browse.kind !== 'timeline';
  $('surprise').hidden = browse.kind !== 'revisit' || !state.data?.nodes.length;
  $('back').hidden = !browse.category && !browse.trail.length && !browse.anchor && !browse.end;
  $('older').hidden = !state.data?.next;
  $('newer').hidden = !browse.cursors.length || !!browse.trail.length || !!browse.end;
  $('path').hidden = !!state.data?.grouped;
  $('path').textContent = browse.picking ? 'Cancel path search' : 'Find path';
  $('path').setAttribute('aria-pressed', String(browse.picking));
  const crumbs = browse.trail.map(item => item.label);
  $('trail').textContent = browse.picking ? (browse.start ? 'Choose a destination memory' : 'Choose a starting memory')
    : crumbs.length ? crumbs.slice(-3).join('  ›  ') : browse.end ? 'Shortest path'
    : browse.anchor ? 'Linked to ' + browse.anchor.label : '';
  $('trail').title = browse.picking && browse.start ? browse.start.label : crumbs.join(' › ');
}
function pathClick(item) {
  if (!browse.start) {
    browse.start = item;
    clearSearch();
    toolsForView();
    $('q').focus();
  } else if (browse.start.id !== item.id) {
    browse.trail = [];
    browse.end = item;
    browse.picking = false;
    clearSearch();
    loadGraph();
  } else status('Choose a different memory.');
}

function browseItem(id) {
  return state.searchResults?.find(n => n.id === id) || state.data?.nodes.find(n => n.id === id) || {id, label: 'Memory'};
}
function openGroup(id) {
  const group = state.data?.grouped && state.data.nodes.find(n => n.id === id);
  if (!group) return false;
  clearSearch();
  browse.cursors = [];
  if (!browse.category) {
    browse.category = group.type;
    renderGroups(state.data.groups);
  } else {
    browse.month = group.month;
    setMode('list',true);
  }
  return true;
}
function visit(id) {
  if (openGroup(id)) return;
  const item = browseItem(id);
  if (browse.picking) return pathClick(item);
  if (state.legacy || !isMemory()) return select(id);
  if (graphFetch && state.mode === 'explore' && explorer) return;
  if (browse.trail.at(-1)?.id === id) return select(id);
  browse.trail.push(item);
  clearSearch();
  loadGraph();
}

function resetBrowse() {
  clearJourney();
  browse.category = browse.month = null;
  browse.cursors = [];
}
function followFrom(item, action) {
  clearSearch();
  resetBrowse();
  if (!isMemory()) {
    state.view = 'memories';
    switchTabs();
  }
  if (action === 'path') {
    browse.start = item; browse.picking = true;
    closePanel(); toolsForView(); $('q').focus();
    if (!state.data || (state.data.view && state.data.view !== 'memories') || state.data.path || state.data.near) loadGraph();
  } else if (action === 'revisit') {
    browse.kind = 'revisit'; browse.anchor = item;
    setMode('list', true);
  } else {
    browse.trail.push(item);
    setMode('explore', true);
  }
}
function describe(data) {
  if (data.grouped) return data.total.toLocaleString() + (browse.category ? ' · ' + browse.category + ' · Choose a month' : ' memories · Choose a type');
  if (data.page && data.nodes.length && !data.edges.length && state.mode !== 'list')
    return 'No recorded links within this page · Open a memory to see its neighbors';
  if (data.path) return data.path.length ? count(data.edges.length, 'link', 'links') + ' · arrows show the recorded direction' : 'No connection in this scope.';
  if (data.near) return count(data.nodes.length - 1, 'neighbor', 'neighbors') + (data.clipped ? ' shown · refine with search' : '');
  return ({
    decisions: 'Open a decision to see revisions, reasons and quotes.',
    timeline: 'Current versions recorded through ' + $('day').value + ' UTC',
    conflicts: 'Explicit disagreements · open a relation for its evidence.',
    revisit: 'Recorded at least 30 days ago, with no citation in the last 30 days.',
    connections: count(data.nodes.length,'memory','memories') + ' · ' + count(data.edges.length,'recorded link','recorded links'),
    library: [browse.category, browse.month].filter(Boolean).join(' · '),
    notes: 'Recent memories · Attachments are in All entries',
    recent: 'Newest entries first'
  })[browse.kind];
}
function resultHint(data) {
  if (data.path) return 'No recorded path in this scope.';
  if (data.page) return ({
    connections:'No recorded links in this scope. Browse Library or search for a memory.',
    revisit:'No older, uncited memories here.', conflicts:'No explicit contradictions found in this scope.',
    decisions:'No decisions in this scope.', timeline:'No current memories recorded by this date.'
  })[browse.kind] || 'No memories in this scope yet.';
  return emptyText(data);
}
function groupedData(groups) {
  const buckets = new Map();
  let total = 0;
  for (const g of groups) {
    if (browse.category && browse.category !== g.type) continue;
    const key = browse.category ? g.month : g.type;
    const label = browse.category
      ? (key === 'undated' ? 'Undated' : new Date(key + '-01T00:00Z').toLocaleDateString(undefined,{month:'short',year:'numeric',timeZone:'UTC'}))
      : key[0].toUpperCase() + key.slice(1);
    if (!buckets.has(key)) buckets.set(key, {id:'group/' + key, type:g.type, month:g.month, label, count:0});
    buckets.get(key).count += g.count;
    total += g.count;
  }
  const nodes = [...buckets.values()];
  if (!browse.category) nodes.sort((a,b) => b.count-a.count);
  return {page:true, grouped:true, groups, total, nodes, edges:[]};
}
function renderGroups(groups) {
  dropRenderer();
  state.data = {...groupedData(groups), scopeKey:state.scope, hasLinks:true};
  if (state.data.nodes.length > 300) return setMode('list',true);
  toolsForView();
  renderData();
}
async function fetchView(signal) {
  const scope = state.scope, links = state.mode !== 'list';
  if (isMemory() && !state.legacy) {
    if (browse.end && !browse.trail.length) {
      return api('api/discover', {kind:'path', scope, from:browse.start.id, to:browse.end.id}, signal);
    }
    const focus = browse.trail.at(-1);
    if (focus) {
      const data = await api('api/graph', {view:'around', scope, id:focus.id, lite:true}, signal);
      if (data.too_large) throw new Error('Too many connections to display at once.');
      return {...data, near:focus.id};
    }
    if (browse.kind !== 'highlights') {
      try {
        const data = await api('api/discover', {kind:browse.kind, scope, links, cursor:browse.cursors.at(-1),
          category:browse.month ? browse.category : null, month:browse.month,
          before:browse.kind === 'timeline' ? $('day').value : '', from:browse.anchor?.id}, signal);
        return data.groups ? groupedData(data.groups) : {...data, page:true};
      } catch (error) {
        if (error.code !== 404 || signal.aborted) throw error;
        state.legacy = true; // The Python comparison server predates the discovery endpoint.
      }
    }
  }
  return api('api/graph', {view:state.view, scope, all:showAll(), lite:isMemory() && !links && !state.legacy,
    responsibility:state.view === 'loops' ? state.responsibility : ''}, signal);
}

function sliceMap(data) {
  if (state.mode !== 'explore' || data.nodes.length <= 300) return data;
  if (data.path) throw new Error('This path is too long to draw in 3D. Switch to List to see every step.');
  const nodes = data.nodes.filter(n => n.id === data.near).concat(data.nodes.filter(n => n.id !== data.near).slice(0,299));
  const ids = new Set(nodes.map(n => n.id));
  return {...data, clipped:true, nodes, edges:data.edges.filter(e => ids.has(e.src) && ids.has(e.dst))};
}
async function loadGraph() {
  abortGraph();
  state.emptyMessage = null;
  const request = graphFetch = new AbortController();
  let timedOut = false;
  const deadline = setTimeout(() => { timedOut = true; request.abort(); }, GRAPH_TIMEOUT_MS);
  select(null);
  const flying = state.mode === 'explore' && explorer && (browse.trail.length || state.data?.near) && state.data?.scopeKey === state.scope;
  if (!flying) dropRenderer();
  $('list-view').scrollTop = 0;
  state.data = null;
  $('list-view').replaceChildren();
  $('list-view').hidden = true;
  $('legend').hidden = $('graph-tools').hidden = true;
  toolsForView();
  sidelist();
  status('');
  showState(flying ? null : 'Loading memories…');
  if (flying) status('Opening connections…');
  if (state.mode === 'list' && state.searchResults) updateSearchView();
  try {
    const [result] = await Promise.all([fetchView(request.signal), prepareMode(state.mode)]);
    if (graphFetch !== request) return;
    if (result.grouped && result.nodes.length > 300) { state.mode = 'list'; syncMode(); }
    const data = state.data = sliceMap({...result, scopeKey:state.scope, hasLinks:state.mode !== 'list' || !!result.near || !!result.path});
    if (data.near) {
      const focus = data.nodes.find(node => node.id === data.near);
      if (focus) browse.trail[browse.trail.length - 1] = focus;
    }
    toolsForView();
    showState(null);
    renderData();
    if (data.near && !narrow.matches && state.mode === 'explore') select(data.near);
  } catch (error) {
    if (graphFetch !== request || (request.signal.aborted && !timedOut)) return;
    const message = timedOut ? 'The viewer timed out. Try a narrower scope.' : 'Could not load: ' + error.message;
    state.emptyMessage = message;
    if (state.mode === 'list' && state.searchResults) status(message);
    else showState(message, true);
  } finally {
    clearTimeout(deadline);
    if (graphFetch === request) graphFetch = null;
  }
}

function emptyText(data) {
  if (state.view === 'loops') {
    const hint = state.responsibility === '' && data.loops.unresolved
      ? ` ${count(data.loops.unresolved, 'loop has', 'loops have')} no assignee; choose "Unresolved" to see them.` : '';
    return `No open loops ${ROLE_FILTER[state.responsibility]} in this scope.${hint}`;
  }
  return state.view === 'behaviors' ? 'No learned behaviors in this scope yet.' : 'No memories in this scope yet.';
}

function tooLargeText(data) {
  return state.view === 'loops'
    ? 'There are more unconfirmed loop candidates than this page can list at once. Turn off "Show all" or narrow the scope.'
    : `${data.total_nodes.toLocaleString()} memories is more than this page can draw at once. Turn off "Show all" or narrow the scope.`;
}

// Each view only needs its own renderer.
function renderData() {
  const data = state.data;
  if (!data) return;
  if (!explorer || state.mode !== 'explore') dropRenderer();
  const graphMode = state.mode !== 'list';
  $('list-view').hidden = graphMode;
  $('legend').hidden = !graphMode || !!data.grouped;
  $('legend-toggle').hidden = !!data.grouped;
  $('graph-tools').hidden = !graphMode;
  if (graphMode) legend();
  sidelist();
  if (data.too_large) {
    // The loop list does not depend on drawing the graph, so it still shows the assigned loops.
    if (state.view === 'loops' && !graphMode) {
      renderList(data);
      status(tooLargeText(data));
    } else {
      $('list-view').replaceChildren();
      state.emptyMessage = tooLargeText(data);
      showState(state.emptyMessage);
    }
    return;
  }
  if (state.mode === 'explore') {
    $('flight').hidden = !!data.grouped || data.nodes.length < 2;
    explorer ??= window.createExplorer($('canvas'), {onSelect:visit, onFlight:syncFlight, color:nodeColor, overlayBoxes, reducedMotion:reducedMotion.matches});
    explorer.update(data, data.near || data.path?.[0] || null);
  } else if (graphMode) {
    state.graph = buildGraph(data);
    state.moved = new Set();
    updateFocus();
    render(state.graph);
    if (!data.grouped) layout(state.graph);
  } else {
    renderList(data);
  }
  const empty = state.view === 'loops' ? !(data.loops.items || []).length && !data.loops.candidates.total
    : !data.nodes.some(node => state.view !== 'behaviors' || node.behavior);
  state.emptyMessage = empty ? resultHint(data) : null;
  const searching = !graphMode && state.searchResults;
  showState(searching ? null : state.emptyMessage);
  status(searching || empty ? '' : summary(data));
}

function statusBadge(loop) {
  const [cls, text] = loop.deferred ? ['deferred', 'Deferred'] : loop.overdue ? ['overdue', 'Overdue']
    : loop.due_at ? ['due', 'Due'] : ['open', 'No date'];
  return el('span', {class: `badge ${cls}`}, text);
}

function loopRow(item, onActivate) {
  return row(onActivate, el('span', {class: 'cell what'}, item.label),
    el('span', {class: 'cell who'}, roleText(item.loop.responsibility)),
    el('span', {class: 'cell due'}, item.loop.due_at ? when(item.loop.due_at) : '—'),
    el('span', {class: 'cell status'}, statusBadge(item.loop)));
}

function loopHeader() {
  return el('li', {class: 'head', 'aria-hidden': 'true'}, ['What', 'Who', 'Due', 'Status'].map(text => el('span', {class: 'cell'}, text)));
}

function memoryRow(item, action) {
  const dot = el('span', {class:'dot'});
  dot.style.backgroundColor = typeColor(item.type);
  return row(action, el('span', {class:'memory-type'}, dot, item.type),
    el('span', {class:'memory-label'}, item.label),
    el('span', {class:'meta'}, [...(item.scope || []), when(item.at)].filter(Boolean).join(' · ')));
}
function connectionRows(data) {
  const nodes = new Map(data.nodes.map(n => [n.id, n]));
  const open = id => memoryRow(nodes.get(id), () => select(id));
  const parts = [];
  for (const [i, edge] of data.edges.entries()) {
    const from = data.path?.[i] || edge.src;
    const to = from === edge.src ? edge.dst : edge.src;
    if (!data.path || !i) parts.push(open(from));
    const name = edge.rel.replaceAll('_',' ');
    parts.push(row(() => linkEvidence(edge, nodes), el('span', {class:'predicate'},
      from === edge.src ? '↓ ' + name : '↑ ' + name), el('span', {class:'meta'}, 'View evidence')));
    parts.push(open(to));
  }
  return parts;
}
async function linkEvidence(edge, nodes) {
  const current = claim('panel');
  const title = el('h3', {}, nodes.get(edge.src).label, ' → ', edge.rel.replaceAll('_', ' '), ' → ', nodes.get(edge.dst).label);
  openPanel([title, el('p', {}, 'Loading evidence…')]);
  try {
    const history = await api('../history/' + encodeURIComponent(edge.id));
    if (current()) openPanel([title, historyPanel(history.versions)]);
  } catch (error) {
    if (current()) openPanel([title, error.message]);
  }
}
function discoveryList(data) {
  if (data.grouped) return data.nodes.map(n => memoryRow({...n, label:n.label + ' · ' + n.count.toLocaleString()}, () => openGroup(n.id)));
  if (data.path || (data.page && browse.kind === 'conflicts')) return connectionRows(data);
  const items = [];
  let day;
  for (const node of data.nodes) {
    if (browse.kind === 'timeline' && data.page && day !== node.at.slice(0,10)) {
      day = node.at.slice(0,10);
      items.push(el('li', {class:'day'}, day));
    }
    items.push(memoryRow(node, () => select(node.id)));
  }
  return items;
}

function renderList(data) {
  const box = $('list-view'), parts = searchParts('h2');
  if (state.searchResults) {
    box.replaceChildren(el('div', {class: 'list-inner'}, parts));
    return;
  }
  if (!data) return;
  if (data.page || data.path || data.near) {
    parts.push(el('ol', {class:'rows memories'}, discoveryList(data)));
  } else if (state.view === 'loops') {
    const items = data.loops.items || [], candidates = data.loops.candidates;
    if (items.length) {
      parts.push(el('h2', {}, `Open loops ${ROLE_FILTER[state.responsibility]} (${items.length.toLocaleString()})`),
        el('ol', {class: 'rows table'}, loopHeader(), items.map(item => loopRow(item,
          () => item.kind === 'relation' ? showRelation(item) : select(item.id)))));
    }
    if (candidates.items.length) {
      parts.push(el('h2', {}, `Unconfirmed loop candidates (${candidates.total.toLocaleString()})`),
        el('p', {class: 'meta'}, 'Extracted from conversations but not yet confirmed as memories.'),
        el('ol', {class: 'rows table'}, loopHeader(), candidates.items.map(item => loopRow(item, () => showCandidate(item.id)))));
      if (candidates.total > candidates.items.length) {
        parts.push(el('p', {class: 'meta'}, `Showing ${candidates.items.length.toLocaleString()}. Turn on "Show all" to list every candidate.`));
      }
    }
  } else if (!data.too_large) {
    const behaviors = state.view === 'behaviors';
    const nodes = data.nodes.filter(node => !behaviors || node.behavior)
      .sort((a, b) => (behaviors ? (a.behavior === 'explicit_user' ? 0 : 1) - (b.behavior === 'explicit_user' ? 0 : 1) : 0)
        || b.weight - a.weight || String(b.at).localeCompare(String(a.at)));
    if (nodes.length) {
      parts.push(el('ol', {class: 'rows'}, nodes.slice(0, LIST_LIMIT).map(node => row(() => select(node.id),
        behaviors ? el('span', {class: `badge ${node.behavior === 'explicit_user' ? 'explicit' : 'inferred'}`},
          node.behavior === 'explicit_user' ? 'You said' : 'Learned')
          : el('span', {class: 'badge'}, node.type),
        node.label,
        el('div', {class: 'meta'}, [node.scope.join(' + '), when(node.at)].filter(Boolean).join(' · '))))));
      if (nodes.length > LIST_LIMIT) parts.push(el('p', {class: 'meta'}, `Showing the first ${LIST_LIMIT.toLocaleString()}; search to find others.`));
    }
  }
  box.replaceChildren(el('div', {class: 'list-inner'}, parts));
}

async function showRelation(item) {
  const current = claim('panel');
  state.selected = null;
  if ($('panel').hidden) openPanel([el('p', {class: 'loading'}, 'Loading…')]);
  const head = [el('div', {class: 'meta'}, el('span', {class: 'badge'}, 'relation'), 'open loop on a link between two memories'),
    el('div', {class: 'text'}, item.label),
    el('p', {}, statusBadge(item.loop), loopText(item.loop)),
    el('ol', {class: 'rows'}, [['From', item.src], ['To', item.dst]].filter(([, id]) => id).map(([text, id]) =>
      row(() => select(id), el('span', {class: 'meta'}, `${text}: `), 'open memory')))];
  try {
    const {versions} = await api(`../history/${encodeURIComponent(item.id)}`);
    if (!current()) return;
    openPanel([head, historyPanel(versions)]);
  } catch (error) {
    if (current()) openPanel([head, el('p', {class: 'meta'}, `Could not load history: ${error.message}`)]);
  }
}

// Search covers all memories in the chosen scope, whichever tab is open.
function searchParts(heading) {
  if (!state.searchResults) return [];
  const results = state.searchResults;
  return [el(heading, {}, `Memory search results (${results.length})`),
    results.length ? el('ol', {class: 'rows'}, results.map(item => row(() => reveal(item.id),
      el('span', {class: 'badge'}, item.type), item.label))) : el('p', {class: 'meta'}, 'No memories match.'),
    results.length >= SEARCH_LIMIT ? el('p', {class: 'meta'}, `Showing the best ${SEARCH_LIMIT}; refine the search to see others.`) : null]
    .filter(Boolean);
}

function sidelist() {
  const box = $('sidelist');
  // List mode shows search results at the top of the list instead of beside it.
  if (state.mode === 'list') { box.hidden = true; box.replaceChildren(); return; }
  const parts = searchParts('h3');
  const data = state.data;
  if (data && !state.searchResults && (data.path || (data.page && browse.kind === 'conflicts')) && data.edges.length) {
    parts.push(el('h3', {}, data.path ? 'Recorded path' : 'Contradictions'), el('ol', {class:'rows'}, connectionRows(data)));
  }
  // In graph mode loop candidates are not drawn, so they stay listed beside the graph.
  if (state.view === 'loops' && state.mode === 'graph' && state.data && state.data.loops.candidates.total) {
    const {candidates} = state.data.loops;
    parts.push(el('h3', {}, `Unconfirmed loop candidates (${candidates.total})`),
      el('ol', {class: 'rows'}, candidates.items.map(item => row(() => showCandidate(item.id),
        statusBadge(item.loop), item.label, el('div', {class: 'meta'}, loopText(item.loop))))));
    if (candidates.total > candidates.items.length) parts.push(el('p', {class: 'meta'}, `Showing ${candidates.items.length}. Turn on "Show all" to list every candidate.`));
  }
  const titles = parts.filter(part => part.tagName === 'H3').map(part => part.textContent);
  const toggle = el('button', {type: 'button', class: 'sheet-toggle', 'aria-expanded': String(!state.sideCollapsed),
    'aria-controls': 'sidelist-body', onclick: () => { state.sideCollapsed = !state.sideCollapsed; sidelist(); }},
  state.sideCollapsed ? titles.join(' · ') : 'Hide list');
  const body = el('div', {id: 'sidelist-body'}, parts);
  body.hidden = state.sideCollapsed;
  box.replaceChildren(toggle, body);
  box.hidden = !parts.length;
}

async function select(node) {
  if (node && openGroup(node)) return;
  if (node && browse.picking) return pathClick(browseItem(node));
  state.selected = node;
  state.renderer && state.renderer.refresh();
  if (!node) return closePanel();
  const current = claim('panel');
  openPanel([el('p', {class: 'loading'}, 'Loading…')]);
  $('panel').scrollTop = 0;
  try {
    const detail = await api(`api/node/${encodeURIComponent(node)}`, {scope:state.legacy ? '' : state.scope});
    if (!current()) return;
    // Links and search can point outside the chosen scope; keep that memory's text out of this view.
    if (state.scope && !detail.scope.includes(state.scope)) {
      return openPanel([el('p', {class: 'meta'}, `This memory is outside the ${state.scope} scope. Change the scope filter to view it.`)]);
    }
    const history = el('div', {class:'history'}, 'Loading evidence…');
    openPanel(nodePanel(detail, history));
    try {
      const {versions} = await api(`../history/${encodeURIComponent(node)}`);
      if (current()) history.replaceChildren(...historyPanel(versions).flat(Infinity));
    } catch (error) {
      if (current()) history.textContent = 'Could not load evidence: ' + error.message;
    }
  } catch (error) {
    if (current()) openPanel([el('p', {}, `Could not load details: ${error.message}`)]);
  }
}

function nodePanel(detail, history) {
  const title = displayName({...detail, label:detail.text});
  const parts = [el('div', {class: 'meta'}, el('span', {class: 'badge'}, detail.type), detail.scope.join(' + ')),
    el('div', {class: 'text'}, title)];
  if (title !== detail.text) parts.push(el('details', {}, el('summary', {}, 'Original filename'), el('code', {}, detail.text)));
  if (!state.legacy) {
    const item = {id:detail.id, label:title.slice(0,70)};
    parts.push(el('div', {class:'actions'}, [['explore','Explore 3D'], ['path','Find path to…'], ['revisit','Rediscover related']].map(
      ([key, text]) => el('button', {type:'button', onclick:() => followFrom(item,key)}, text))));
  }
  if (detail.type === 'decision') parts.push(history);
  if (detail.loop) parts.push(el('p', {}, el('span', {class: detail.loop.overdue ? 'badge overdue' : 'badge loop'}, 'loop'), loopText(detail.loop)));
  if (detail.behavior) {
    const b = detail.behavior;
    parts.push(el('h3', {}, b.authority === 'explicit_user' ? 'Behavior — you said this' : 'Behavior — inferred lesson'),
      el('dl', {}, el('dt', {}, 'When'), el('dd', {}, b.applicability), el('dt', {}, 'Do'), el('dd', {}, b.conduct),
        el('dt', {}, 'Why'), el('dd', {}, b.rationale),
        b.exceptions.length ? [el('dt', {}, 'Except'), el('dd', {}, b.exceptions.join('\n'))] : null));
  }
  if (detail.links.length) {
    parts.push(el('h3', {class: 'links'}, `Connections (${detail.links_total ?? detail.links.length})`), el('ol', {class: 'rows'}, detail.links.map(link =>
      row(() => reveal(link.id), el('span', {class: 'meta'}, link.outgoing ? `${link.rel} → ` : `← ${link.rel} `),
        el('span', {class: 'badge'}, link.type), link.label))));
  }
  if (detail.type !== 'decision') parts.push(history);
  return parts;
}

function historyPanel(versions) {
  const visible = versions.filter(v => !v.forgotten && (!(graphView() || onMap()) || !state.scope || !v.scope || v.scope.includes(state.scope)));
  const complete = visible.length === versions.length;
  versions = visible;
  if (!versions.length) return [el('p', {class: 'meta'}, 'No history recorded.')];
  return [el('h3', {}, 'History and evidence'), versions.map(version => el('div', {class: 'version'},
    el('div', {class: 'meta'}, `v${version.version} · ${version.state} · ${when(version.recorded_at)}${version.actor ? ` · ${version.actor}` : ''}`),
    version.why ? el('div', {}, version.why) : null,
    complete && version.version > 1 && version.diff?.length ? el('details', {}, el('summary', {}, 'What changed'),
      version.diff.map(change => el('p', {}, change.old && el('del', {}, change.old), ' ', change.new && el('ins', {}, change.new)))) : null,
    version.text && versions.length > 1 ? el('div', {class: 'text'}, version.text) : null,
    (version.evidence || []).map(item => el('blockquote', {}, item.quote)))) ];
}

async function reveal(id) {
  if (browse.picking) return pathClick(browseItem(id));
  if (state.mode === 'explore' || state.data?.grouped) return visit(id);
  const graph = state.graph;
  if (!graph) return select(id);
  if (!graph.hasNode(id)) {
    const current = claim('panel');
    try {
      const data = await api('api/graph', {view: 'around', id, scope: state.scope, lite: !state.legacy}, AbortSignal.timeout(GRAPH_TIMEOUT_MS));
      if (!current() || state.graph !== graph) return;
      const anchor = data.nodes.map(node => node.id).find(node => graph.hasNode(node));
      const base = anchor ? graph.getNodeAttributes(anchor) : {x: 0, y: 0};
      for (const node of data.nodes) {
        if (!graph.hasNode(node.id)) addNode(graph, node, base.x + (Math.random() - .5) * 20, base.y + (Math.random() - .5) * 20);
      }
      for (const edge of data.edges) addEdge(graph, edge);
      updateFocus();
      status(summary(state.data));
    } catch (error) {
      if (current() && state.graph === graph) status(`Could not open: ${error.message}`);
      return;
    }
  }
  if (!state.renderer) return select(id);
  const position = state.renderer.getNodeDisplayData(id);
  if (position) state.renderer.getCamera().animate({x: position.x, y: position.y, ratio: 0.25}, {duration: motion(400)});
  select(id);
}

function openPanel(children) {
  const panel = $('panel'), opening = panel.hidden;
  $('panel-body').replaceChildren(...children.flat(Infinity).filter(child => child !== null && child !== undefined));
  if (!opening) return;
  // Remember where the reader was so closing the details returns them there.
  state.returnFocus = panel.contains(document.activeElement) ? state.returnFocus : document.activeElement;
  panel.hidden = false;
  cover(true);
  panel.scrollTop = 0;
  panel.focus({preventScroll: true});
}
// On narrow screens the details panel covers the page; keep the hidden page out of the tab order.
const narrow = matchMedia('(max-width: 760px)');
function cover(open) {
  for (const node of [document.querySelector('header'), ...document.querySelectorAll('main > section')]) node.inert = open && narrow.matches;
}
narrow.addEventListener('change', () => cover(!$('panel').hidden));
function closePanel() {
  claim('panel');
  panelRequest?.abort();
  panelRequest = null;
  const panel = $('panel'), wasOpen = !panel.hidden, hadFocus = panel.contains(document.activeElement);
  panel.hidden = true;
  cover(false);
  $('panel-body').replaceChildren();
  const target = state.returnFocus;
  state.returnFocus = null;
  if (wasOpen && hadFocus && target && target.isConnected && target !== document.body) target.focus({preventScroll: true});
}

function search(event) {
  event.preventDefault();
  runSearch($('q').value.trim());
}

let searchFetch = null;
function clearSearch() {
  searchFetch?.abort(); searchFetch = null;
  state.matches.clear(); state.searchResults = null; state.searchQuery = '';
  $('q').value = '';
  $('feedback').hidden = true;
  $('feedback').textContent = '';
  updateSearchView();
}
function updateSearchView() {
  if (onMap()) return mapList();
  if (!graphView()) return;
  updateFocus();
  if (state.renderer) {
    state.renderer.refresh();
    if (state.matches.size) fitMatches();
    else state.renderer.getCamera().animatedReset({duration: motion(300)});
  }
  if (state.mode === 'list') {
    if (state.searchResults) {
      $('list-view').hidden = false;
      renderList(state.data);
      showState(null);
      status('');
    } else if (state.data) {
      renderList(state.data);
      showState(state.emptyMessage);
      status(summary(state.data));
    } else {
      $('list-view').replaceChildren();
      if (graphFetch) showState('Loading memories…');
      else if (state.emptyMessage) showState(state.emptyMessage, true);
    }
  }
  sidelist();
}
async function runSearch(q) {
  if (!q) return clearSearch();
  if (!graphView() && !onMap()) { setView(state.legacy ? 'memories' : 'map'); $('q').value = q; }
  searchFetch?.abort();
  const request = searchFetch = new AbortController();
  state.searchQuery = q; state.sideCollapsed = false;
  state.searchResults = null; state.matches.clear();
  updateSearchView();
  $('feedback').hidden = false;
  $('feedback').textContent = 'Searching…';
  try {
    const data = await api('api/search', {q, scope:state.scope, limit:SEARCH_LIMIT},
      AbortSignal.any([request.signal, AbortSignal.timeout(GRAPH_TIMEOUT_MS)]));
    if (request !== searchFetch) return;
    state.searchResults = data.results;
    state.matches = new Set(data.results.map(item => item.id));
    $('feedback').hidden = true;
    updateSearchView();
    $('list-view').scrollTop = 0;
  } catch (error) {
    if (request === searchFetch) $('feedback').textContent = 'Search failed: ' + error.message;
  } finally {
    if (request === searchFetch) { searchFetch = null; if (onMap()) mapList(); }
  }
}

// The map is the default view: only memories and their connections. Everything technical is one
// explicit step away, in a memory's Details or behind Tools.
const mapView = {listing: false, view: null, key: ''};
let panelRequest = null;
// A quick trip across the map can finish many requests within one timeout period.
// Release each deadline as soon as its body has been read.
async function mapRequest(path, params, signal) {
  const deadline = new AbortController();
  const timer = setTimeout(() => deadline.abort(), GRAPH_TIMEOUT_MS);
  try {
    return await api(path, params, AbortSignal.any([signal, deadline.signal]));
  } finally {
    clearTimeout(timer);
  }
}
async function openMap() {
  const current = claim('map');
  mapView.listing = false; mapView.view = null; mapView.key = '';
  $('map-trail').replaceChildren(); $('map-status').textContent = ''; $('map-refresh').hidden = true;
  mapList();
  closePanel();
  try { await script('map.js'); } catch (error) {
    if (current()) mapMessage('Could not load the map: ' + error.message, openMap);
    return;
  }
  if (!current() || !onMap()) return;
  map ??= window.createMap($('map'), {css, color: typeColor, name: displayName, reducedMotion: () => reducedMotion.matches,
    covered: () => $('map-list').hidden || narrow.matches ? 0 : $('map-list').offsetWidth + 16,
    request: (params, signal) => mapRequest('api/map', params, signal),
    onInvalidate: () => { closePanel(); clearSearch(); },
    overlays: mapOverlays, onFlight: syncMapFlight,
    onSelect: id => id ? openMemory(id) : closePanel(), onView: showMapView, onMessage: mapMessage});
  map.show(state.scope);
}
// Boxes the names on the map must keep clear of.
function mapOverlays() {
  const base = $('map').getBoundingClientRect(), boxes = [];
  for (const id of ['map-trail', 'map-status', 'map-flight', 'map-hint', 'map-refresh', 'map-list', 'map-tools']) {
    const rect = $(id).getBoundingClientRect();
    if (rect.width && rect.height) boxes.push([rect.left - base.left, rect.top - base.top, rect.width, rect.height]);
  }
  return boxes;
}
function syncMapFlight(active) {
  $('map-hint').hidden = !active;
  for (const button of document.querySelectorAll('[data-map-flight]')) button.setAttribute('aria-pressed', String((button.dataset.mapFlight === 'fly') === active));
  for (const [id, label] of [['map-in', active ? 'Move forward' : 'Zoom in'], ['map-out', active ? 'Move backward' : 'Zoom out']]) {
    $(id).title = label;
    $(id).setAttribute('aria-label', label);
  }
}
function mapMessage(text, retry, small, error) {
  // The Python comparison service has no map; it keeps the lists it always had.
  if (error?.code === 404 && !small) { state.legacy = true; return setView('memories'); }
  const box = $('map-state');
  box.hidden = !text;
  box.classList.toggle('small', Boolean(small));
  box.replaceChildren(...(text ? [el('span', {}, text), retry ? el('button', {type: 'button', onclick: retry}, 'Retry') : null].filter(Boolean) : []));
}
function showMapView(view) {
  mapView.view = view;
  const key = JSON.stringify([view.trail, view.memories, view.links, view.hidden, view.newer]);
  if (key === mapView.key) return;
  mapView.key = key;
  $('map-trail').replaceChildren(...view.trail.map((step, i) => el('button', {type: 'button', onclick: () => map.open(step.key),
    ...(i === view.trail.length - 1 ? {'aria-current': 'location'} : {})}, step.name)));
  $('map-status').textContent = view.trail.length ? [count(view.memories, 'memory', 'memories'), count(view.links, 'connection', 'connections'),
    view.hidden ? `${view.hidden.toLocaleString()} not drawn at this zoom` : ''].filter(Boolean).join(' · ') : '';
  $('map-refresh').hidden = !view.newer;
  if (mapView.listing) mapList();
}
// One list for two uses: search results, or what the current cluster holds.
function mapList() {
  const list = $('map-list'), searching = Boolean(state.searchQuery);
  list.hidden = !searching && !mapView.listing;
  $('map-contents').setAttribute('aria-expanded', String(mapView.listing && !searching));
  if (list.hidden) return list.replaceChildren();
  const go = action => () => { if (narrow.matches) { mapView.listing = false; clearSearch(); } action(); };
  const close = el('button', {type: 'button', class: 'map-list-close', 'aria-label': 'Close list',
    onclick: () => { mapView.listing = false; clearSearch(); }}, '×');
  const dot = type => { const mark = el('span', {class: 'dot'}); mark.style.background = typeColor(type); return mark; };
  if (searching) {
    const found = state.searchResults;
    const heading = found ? (found.length ? (found.length === SEARCH_LIMIT ? `First ${SEARCH_LIMIT} matches` : count(found.length, 'match', 'matches')) : 'No matches in this scope')
      : searchFetch ? 'Searching…' : $('feedback').textContent;
    return list.replaceChildren(close, el('h2', {}, heading), el('ol', {class: 'rows'}, (found || []).map(item =>
      row(go(() => map?.goTo(item.id)), dot(item.type), el('span', {}, item.label)))));
  }
  const view = mapView.view;
  list.replaceChildren(close, el('h2', {}, view?.trail.at(-1)?.name || 'All memories'), el('ol', {class: 'rows'}, (view?.here || []).map(child =>
    row(go(() => map?.enter(child)), dot(child.type), el('span', {}, child.name), child.key === undefined ? null : el('span', {class: 'meta'}, child.count.toLocaleString())))));
}
async function openMemory(id, after = [null]) {
  const current = claim('panel');
  panelRequest?.abort();
  const request = panelRequest = new AbortController();
  if (after.length === 1) { openPanel([el('p', {class: 'loading'}, 'Loading…')]); $('panel').scrollTop = 0; }
  try {
    const detail = await mapRequest(`api/node/${encodeURIComponent(id)}`, {scope: state.scope, links_after: after.at(-1)}, request.signal);
    if (!current()) return;
    const technical = el('div');
    const more = el('details', {class: 'technical', ontoggle: () => { if (more.open && !technical.childNodes.length) technicalDetails(detail, technical); }},
      el('summary', {}, 'Details'), technical);
    const first = (after.length - 1) * 200, total = detail.links_total ?? detail.links.length;
    openPanel([el('div', {class: 'text'}, displayName({...detail, label: detail.text})),
      el('h3', {}, total ? count(total, 'connection', 'connections') : 'No connections'),
      total ? el('ol', {class: 'rows', id: 'map-links'}, detail.links.map(link => {
        const rel = el('span', {class: 'meta'}, link.rel.replaceAll('_', ' ') + (link.outgoing ? '' : ' this'));
        return row(() => map?.goTo(link.id), ...(link.outgoing ? [rel, ' ', link.label] : [link.label, ' ', rel]));
      })) : null,
      total > detail.links.length ? el('div', {class: 'pager'},
        after.length > 1 ? el('button', {type: 'button', onclick: () => openMemory(id, after.slice(0, -1))}, 'Previous') : null,
        el('span', {class: 'meta'}, `${(first + 1).toLocaleString()}–${(first + detail.links.length).toLocaleString()}`),
        detail.links_next ? el('button', {type: 'button', onclick: () => openMemory(id, [...after, detail.links_next])}, 'Next') : null) : null,
      more]);
    $('panel').scrollTop = 0;
  } catch (error) {
    if (current()) openPanel([el('p', {}, error.code === 404 ? 'This memory is no longer here.' : `Could not load this memory: ${error.message}`)]);
  }
}
// Loaded only when asked for: type, scope, id, follow-ups, learned behavior, history and evidence.
async function technicalDetails(detail, box) {
  const history = el('div', {class: 'history'}, 'Loading history…');
  const [head, , ...rest] = nodePanel(detail, history);
  box.replaceChildren(head, el('code', {}, detail.id), ...rest.filter(part => part && !part.matches?.('.actions, .rows, h3.links')).flat());
  try {
    const {versions} = await mapRequest(`../history/${encodeURIComponent(detail.id)}`, {}, panelRequest.signal);
    if (box.isConnected) history.replaceChildren(...historyPanel(versions).flat(Infinity));
  } catch (error) {
    if (box.isConnected) history.textContent = 'Could not load history: ' + error.message;
  }
}

// Activity in the last 30 minutes keeps a conversation waiting unless it was compacted; this
// label states only the observed activity, not the processor's admission decision.
const IDLE_MS = 30 * 60 * 1000;
function conversationState(item) {
  if (item.parked) return ['deferred', 'Parked history'];
  return Date.now() - new Date(item.latest_at).getTime() < IDLE_MS ? ['due', 'Active < 30 min'] : ['open', 'Idle'];
}

function listMessage(id, text) {
  $(id).replaceChildren(el('li', {class: 'empty'}, text));
}

// Pages move only when the next page has loaded; the buttons wait while a page is in flight.
const PAGE = 50;
function pager(key, offset, loading) {
  const total = state.totals[key];
  $(`${key}-prev`).disabled = loading || offset === 0;
  $(`${key}-next`).disabled = loading || !Number.isFinite(total) || offset + PAGE >= total;
}

async function loadConversations(offset = state.conv) {
  const current = claim('conversations'), page = PAGE;
  pager('conv', state.conv, true);
  try {
    const {total, items} = await api('api/conversations', {offset, limit: page});
    if (!current()) return;
    state.conv = offset;
    state.totals.conv = total;
    $('conv-total').textContent = `(${total.toLocaleString()})`;
    if (!items.length) listMessage('conversations', 'No conversations are waiting for extraction.');
    else $('conversations').replaceChildren(...items.map(item => {
      const [cls, text] = conversationState(item);
      return row(() => showConversation(item),
        el('span', {class: 'badge'}, harness(item.source)), el('span', {class: `badge ${cls}`}, text),
        `last activity ${when(item.latest_at)}`,
        el('div', {class: 'meta'}, item.conversation_id + (item.parked ? ` · not queued (live cursor ${item.live_cursor})` : '')));
    }));
    pager('conv', state.conv, false);
  } catch (error) {
    if (!current()) return;
    listMessage('conversations', `Could not load: ${error.message}`);
    pager('conv', state.conv, false);
  }
}

async function showConversation(item, after = item.cursor, previous = []) {
  const current = claim('panel');
  if (!previous.length && $('panel').hidden) openPanel([el('p', {class: 'loading'}, 'Loading…')]);
  try {
    const {items} = await api('api/conversation', {source: item.source, conversation_id: item.conversation_id, after, limit: 50});
    if (!current()) return;
    const episodes = previous.concat(items.map(episode => el('div', {class: 'episode'},
      el('div', {class: 'meta'}, `${episode.kind} · ${when(episode.at)}`),
      el('pre', {}, episode.text === null ? '[source text unavailable]' : episode.text + (episode.truncated ? '\n…' : '')))));
    const more = items.length === 50 ? el('button', {type: 'button', onclick: () => showConversation(item, items[items.length - 1].seq, episodes)}, 'Load more') : null;
    openPanel([el('div', {class: 'meta'}, `${harness(item.source)} · ${item.conversation_id}`),
      el('h3', {}, 'Not yet extracted'), episodes.length ? episodes : el('p', {class: 'meta'}, 'No messages.'), more]);
  } catch (error) {
    if (current()) openPanel([el('p', {}, `Could not load conversation: ${error.message}`)]);
  }
}

async function loadCandidates(offset = state.cand) {
  const current = claim('candidates'), page = PAGE;
  pager('cand', state.cand, true);
  try {
    const {total, items} = await api('api/candidates', {q: state.candQuery, offset, limit: page});
    if (!current()) return;
    state.cand = offset;
    state.totals.cand = total;
    $('cand-total').textContent = `(${total.toLocaleString()})`;
    if (!items.length) listMessage('candidates', state.candQuery ? 'No candidates match.' : 'No candidates are waiting.');
    else $('candidates').replaceChildren(...items.map(item => row(() => showCandidate(item.id),
      el('span', {class: 'badge'}, item.type), item.loop ? el('span', {class: 'badge due'}, 'open loop') : null,
      item.decision ? el('span', {class: 'badge'}, item.decision) : null, item.text,
      el('div', {class: 'meta'}, `confidence ${item.confidence.toFixed(2)} · ${item.scope.join(' + ')} · ${when(item.recorded_at)}`))));
    pager('cand', state.cand, false);
  } catch (error) {
    if (!current()) return;
    listMessage('candidates', `Could not load: ${error.message}`);
    pager('cand', state.cand, false);
  }
}

async function showCandidate(id) {
  const current = claim('panel');
  state.selected = null;
  if ($('panel').hidden) openPanel([el('p', {class: 'loading'}, 'Loading…')]);
  try {
    const {versions} = await api(`../history/${encodeURIComponent(id)}`);
    if (!current()) return;
    const first = versions[0] || {};
    openPanel([el('div', {class: 'meta'}, el('span', {class: 'badge'}, first.type || 'candidate'), 'unconfirmed candidate'),
      el('div', {class: 'text'}, first.text || ''), historyPanel(versions)]);
  } catch (error) {
    if (current()) openPanel([el('p', {}, `Could not load candidate: ${error.message}`)]);
  }
}

// On narrow screens the filters sit behind a toggle; mark it while any filter narrows the view.
function markFilters() {
  const active = state.scope || showAll() || (state.view === 'loops' && state.responsibility);
  $('filters-toggle').classList.toggle('active', Boolean(active));
  $('filters-toggle').setAttribute('aria-label', active ? 'Filters (active)' : 'Filters');
}

function centerActiveTab() {
  const active = document.querySelector('#tabs [aria-pressed="true"]'), tabs = $('tabs');
  if (active && tabs.scrollWidth > tabs.clientWidth) tabs.scrollLeft = Math.max(0, active.offsetLeft - (tabs.clientWidth - active.offsetWidth) / 2);
}

function setView(view) {
  const query = $('q').value;
  clearSearch();
  resetBrowse();
  state.view = view;
  if (isMemory() && state.mode !== 'list' && ['recent','notes'].includes(browse.kind)) browse.kind = 'connections';
  if (!isMemory() && state.mode === 'explore') state.mode = 'list';
  switchTabs();
  if (onMap()) openMap();
  else if (graphView()) loadGraph();
  if (query && !graphView()) $('q').value = query;
}
function switchTabs() {
  const view = state.view;
  syncMode();
  toolsForView();
  document.querySelector('header').classList.remove('filters-open');
  $('filters-toggle').setAttribute('aria-expanded', 'false');
  for (const button of document.querySelectorAll('#tabs button')) button.setAttribute('aria-pressed', String(button.dataset.view === view));
  centerActiveTab();
  const unprocessed = view === 'unprocessed', processing = view === 'processing', graphless = unprocessed || processing;
  if (!onMap()) { map?.destroy(); map = null; }
  if (onMap()) document.body.classList.toggle('simple', !state.toolsOpen);
  else { document.body.classList.remove('simple'); state.toolsOpen = false; }
  $('tools-toggle').lastElementChild.textContent = onMap() ? 'Tools' : 'Back to map';
  $('tools-toggle').setAttribute('aria-expanded', String(!document.body.classList.contains('simple')));
  if (graphless || onMap()) {
    abortGraph();
    dropRenderer();
    state.data = null;
  }
  $('graph-view').hidden = graphless || onMap();
  $('map-view').hidden = !onMap();
  $('unprocessed-view').hidden = !unprocessed;
  $('processing-view').hidden = !processing;
  $('responsibility').hidden = view !== 'loops';
  // Scope, "Show all" and List/Graph apply only to the memory views; Unprocessed and Processing are global.
  $('filters').hidden = graphless;
  $('filters-toggle').hidden = graphless;
  $('all-label').textContent = view === 'loops' ? 'All candidates' : 'Show all';
  $('all').checked = showAll();
  markFilters();
  closePanel();
  if (!processing) stopProcessing();
  if (processing) {
    loadProcessing();
  } else if (unprocessed) {
    loadConversations();
    loadCandidates();
  }
}

// Processing dashboard: one compact global summary, at most one request in flight,
// refreshed only while this view is visible. Missing numbers render as "—", never 0.
const PROCESSING_REFRESH_MS = 60000;
const PROCESSING_TIMEOUT_MS = 15000;
const proc = {data: null, rendered: null, at: null, fetch: null, timer: null, error: null};
const num = value => Number.isFinite(value) ? value.toLocaleString() : '—';
const clock = date => date.toLocaleTimeString();

function metric(label, value, help, sub) {
  return [el('dt', {class: sub ? 'sub' : ''}, label), el('dd', {}, value),
    help ? el('dd', {class: 'help'}, help) : null];
}

function card(title, lead, rows, notes) {
  return el('section', {class: 'column proc-card', 'aria-label': title}, el('h2', {}, title),
    lead ? el('p', {class: 'meta'}, lead) : null, el('dl', {class: 'proc-metrics'}, rows),
    notes && notes.length ? el('details', {}, el('summary', {}, 'Definitions'), notes.map(note => el('p', {class: 'meta'}, note))) : null);
}

function errorRows(list) {
  return (list || []).map(item => metric(`${item.state === 'failed' ? 'Failed' : 'Retrying'}: ${item.category}`, num(item.count),
    item.category === 'night_window_closed' ? 'Routine: the consolidation window closed before the job finished.' : null, true));
}

function processingCards(data) {
  const x = data.extraction || {}, c = data.consolidation || {}, h = data.historical || {}, i = data.indexing || {};
  const r = x.remaining || {}, b = x.batched || {}, conv = x.conversations || {};
  const pick = (key, field) => (b[key] || {})[field];
  const coverage = Number.isFinite(r.counted_conversations) && Number.isFinite(x.pending_conversations)
    ? `Counted in ${num(r.counted_conversations)} of ${num(x.pending_conversations)} conversations with live work.` : '';
  const messages = card('Messages awaiting extraction', r.partial
    ? `Partial: ${coverage} The per-request bound was reached, so totals are lower bounds.` : coverage, [
    metric('Ready to extract', num(r.admissible_messages), 'Compacted, or the conversation has been idle 30 minutes.'),
    metric('in a queued batch', num(pick('pending_live', 'messages')), `${num(pick('pending_live', 'jobs'))} jobs`, true),
    metric('being extracted now', num(pick('leased_live', 'messages')), `${num(pick('leased_live', 'jobs'))} leased jobs`, true),
    metric('Waiting for compaction or inactivity', num(r.waiting_messages), 'Captured after the last compaction in a conversation active in the last 30 minutes.'),
    metric('Tool outputs and other input ready / waiting', `${num(r.admissible_other)} / ${num(r.waiting_other)}`, 'Extraction input that is not a user or assistant message.'),
  ], ['Messages are captured user and assistant messages that extraction reads, after each live extraction cursor. Skipped raw records, forgotten sources and legacy instruction text are excluded, using the same predicate as extraction.',
    'Batched counts are distinct messages named by queued or leased extraction jobs. They can exceed a partial lower-bound count of ready messages. A long message remains awaiting extraction until its remaining text has been processed.',
    'Parked historical messages are not included here. Per-message totals for extracted history are not available: this summary counts extraction work as jobs and conversations instead.']);
  const extraction = card('Extraction work', null, [
    metric('Conversations with live work', num(x.pending_conversations), 'Captured records after the live extraction cursor, eligible now or waiting.'),
    metric('in a live job', num(conv.in_live_job), null, true),
    metric('Conversations up to date', num(conv.up_to_date), `${num(conv.parked_live_up_to_date)} more parked conversations have no new live records`),
    metric('Tracked conversations', num(conv.tracked)),
    metric('Jobs queued', num(x.pending_jobs), Number.isFinite(x.retrying_jobs) && x.retrying_jobs ? `${num(x.retrying_jobs)} retrying after an error` : null),
    metric('Jobs running', num(x.leased_jobs)),
    metric('Jobs completed', num(x.completed_jobs), 'Extraction batches finished; not messages, and not consolidation.'),
    metric('Jobs failed', num(x.failed_jobs)),
    errorRows(x.errors),
  ], ['A job is one extraction batch of up to 64 text windows from one conversation. Completed extraction produces candidates; it does not mean they were consolidated or that memory quality was verified.']);
  const consolidation = card('Consolidation', null, [
    metric('Candidates waiting', num(c.pending_candidates), 'Extracted, not yet promoted, rejected or merged.'),
    metric('ready now', num(c.ready_candidates), 'Not deferred to a later review time and not waiting on a human review.', true),
    metric('Jobs queued', num(c.pending_jobs), Number.isFinite(c.retrying_jobs) && c.retrying_jobs ? `${num(c.retrying_jobs)} retrying after an error` : null),
    metric('Jobs running', num(c.leased_jobs)),
    metric('Jobs completed', num(c.completed_jobs)),
    metric('Jobs failed', num(c.failed_jobs)),
    metric('Jobs rebatched', num(c.rebatched_jobs), 'Routine server rebatches, not failures.'),
    errorRows(c.errors),
    metric('Repair groups pending / inspected', `${num((c.repair_groups || {}).pending)} / ${num((c.repair_groups || {}).done)}`),
  ], ['The processor controls the consolidation schedule. Its current schedule and whether it is online are not reported by this service.',
    'Inspected repair groups mean the bounded work was reviewed, not proof of semantic completeness.']);
  const historical = card('Historical backlog', h.active ? `Parked on ${when(h.activated_at)}.` : 'No historical backlog has been parked.', [
    metric('Parked conversations', num(h.parked_conversations), 'Unextracted history set aside: not queued and not processed.'),
    metric('with new live records', num(h.live_pending_conversations), null, true),
    metric('Parked extraction jobs', num(x.parked_jobs), 'Stopped at parking; not failures, not completed.'),
    metric('Parked consolidation jobs', num(c.parked_jobs)),
    metric('Parked candidates', num(h.parked_candidates), 'Stored and searchable, outside consolidation.'),
    metric('Released candidates', num(h.released_candidates), 'Admitted to consolidation through a citation or explicit owner release; not necessarily consolidated yet.'),
    metric('Excluded legacy candidates', num(c.excluded_legacy_candidates), 'Supported only by legacy instruction text; never admitted to consolidation.'),
    metric('On-demand extraction queued / running', `${num(pick('pending_demand', 'messages'))} / ${num(pick('leased_demand', 'messages'))} messages`,
      `${num(pick('pending_demand', 'jobs'))} / ${num(pick('leased_demand', 'jobs'))} jobs, from cited parked history`),
  ], ['Parked history is never counted as processed. Citing a parked passage queues on-demand extraction for exactly that span.']);
  const indexed = i.available === false ? card('Search indexing', 'Indexing is unavailable on this service.', [])
    : card('Search indexing', i.not_counted ? 'No index count is available yet. Other processing counts remain available.'
      : `Counted ${Number.isFinite(i.age_seconds) ? `${num(Math.round(i.age_seconds / 60))} min ago` : 'at an unknown time'}.`, [
      metric('Index units indexed', num(i.indexed)),
      metric('Index units pending', num(i.pending)),
      metric('Index units failed', num(i.failed)),
      metric('Messages not yet chunked', num(i.unprepared_episodes)),
      i.error ? metric('Indexing error', String(i.error)) : null,
    ], ['Index units are message chunks, memories, candidates and media segments, not messages. Search readiness is live; counts are the latest background count.']);
  return [glance(data), messages, extraction, consolidation, historical, indexed];
}

// The few numbers that say whether work is flowing, ahead of the detailed cards.
function glance(data) {
  const x = data.extraction || {}, c = data.consolidation || {}, r = x.remaining || {}, search = (data.indexing || {}).search;
  const sum = (...values) => values.every(Number.isFinite) ? values.reduce((a, b) => a + b, 0) : NaN;
  const failed = sum(x.failed_jobs, c.failed_jobs);
  const tiles = [
    ['Ready to extract', num(r.admissible_messages), r.partial ? 'messages, at least' : 'messages'],
    ['Waiting', num(r.waiting_messages), 'messages in active conversations'],
    ['Jobs running', num(sum(x.leased_jobs, c.leased_jobs)), 'extraction + consolidation'],
    ['Jobs failed', num(failed), 'extraction + consolidation', failed > 0],
    ['Search', search ? (search.ready ? 'Ready' : 'Not ready') : '—',
      search ? `live; cold storage ${search.cold_ready ? 'ready' : 'not ready'}` : 'live readiness', Boolean(search && !search.ready)],
  ];
  return el('section', {class: 'glance', 'aria-label': 'At a glance'}, tiles.map(([label, value, sub, warn]) =>
    el('div', {class: warn ? 'tile warn' : 'tile'}, el('div', {class: 'tile-label'}, label),
      el('div', {class: 'tile-value'}, value), el('div', {class: 'meta'}, sub))));
}

function renderProcessing() {
  const alert = $('proc-alert');
  if (proc.error) {
    alert.hidden = false;
    alert.textContent = proc.data ? `Refresh failed (${proc.error}). Showing data from ${clock(proc.at)}, which may be stale.`
      : `Could not load processing status: ${proc.error}`;
  } else {
    alert.hidden = true;
    alert.textContent = '';
  }
  $('proc-updated').textContent = proc.fetch ? (proc.data ? `Updated ${clock(proc.at)} · refreshing…` : 'Loading…')
    : proc.data ? `Updated ${clock(proc.at)}` : '';
  $('proc-refresh').disabled = Boolean(proc.fetch);
  if (proc.data && proc.rendered !== proc.data) {
    const root = $('proc-cards');
    const open = new Set([...root.querySelectorAll('.proc-card')]
      .filter(section => section.querySelector('details[open]'))
      .map(section => section.getAttribute('aria-label')));
    const focused = root.contains(document.activeElement) && document.activeElement.tagName === 'SUMMARY'
      ? document.activeElement.closest('.proc-card').getAttribute('aria-label') : null;
    root.replaceChildren(...processingCards(proc.data));
    for (const section of root.querySelectorAll('.proc-card')) {
      const title = section.getAttribute('aria-label'), details = section.querySelector('details');
      if (details) details.open = open.has(title);
      if (title === focused) section.querySelector('summary')?.focus({preventScroll: true});
    }
    proc.rendered = proc.data;
  }
  else if (!proc.data && !proc.fetch) $('proc-cards').replaceChildren();
}

function scheduleProcessing() {
  clearTimeout(proc.timer);
  proc.timer = null;
  if (state.view === 'processing' && document.visibilityState === 'visible') proc.timer = setTimeout(loadProcessing, PROCESSING_REFRESH_MS);
}

async function loadProcessing() {
  if (proc.fetch || state.view !== 'processing') return;
  const request = proc.fetch = new AbortController();
  let timedOut = false;
  const deadline = setTimeout(() => { timedOut = true; request.abort(); }, PROCESSING_TIMEOUT_MS);
  clearTimeout(proc.timer);
  renderProcessing();
  try {
    const response = await fetch(new URL('api/processing', location.href), {headers: {Accept: 'application/json'}, signal: request.signal});
    if (response.status === 404) throw new Error('not available on this service');
    if (!response.ok) {
    const error = new Error((await response.json().catch(() => ({}))).detail || response.statusText);
    error.code = response.status;
    throw error;
  }
    proc.data = await response.json();
    proc.at = new Date();
    proc.error = null;
  } catch (error) {
    if (request.signal.aborted && !timedOut) return;
    proc.error = timedOut ? 'request timed out; use Refresh to retry' : error.message;
  } finally {
    clearTimeout(deadline);
    if (proc.fetch === request) proc.fetch = null;
  }
  renderProcessing();
  scheduleProcessing();
}

function stopProcessing() {
  clearTimeout(proc.timer);
  proc.timer = null;
  if (proc.fetch) proc.fetch.abort();
  proc.fetch = null;
}

$('proc-refresh').addEventListener('click', loadProcessing);
document.addEventListener('visibilitychange', () => {
  if (state.view !== 'processing') return;
  if (document.visibilityState !== 'visible') return clearTimeout(proc.timer);
  if (!proc.at || Date.now() - proc.at.getTime() >= PROCESSING_REFRESH_MS) loadProcessing();
  else scheduleProcessing();
});

document.querySelectorAll('#tabs button').forEach(button => button.addEventListener('click', () => setView(button.dataset.view)));
window.addEventListener('resize', centerActiveTab);
$('search').addEventListener('submit', search);
$('q').addEventListener('input', event => { if (!event.target.value && state.searchQuery) runSearch(''); });
const graphView = () => !['map', 'unprocessed', 'processing'].includes(state.view);
function syncMode() {
  for (const button of document.querySelectorAll('#mode button')) button.setAttribute('aria-pressed', String(button.dataset.mode === state.mode));
}
function setMode(mode, reload = false) {
  if (mode === state.mode && !reload) return;
  if (isMemory() && !reload && !browse.trail.length && !browse.end && !browse.picking && !state.legacy) {
    if (mode !== 'list' && state.mode === 'list' && ['recent','notes'].includes(browse.kind)) {
      browse.kind = 'connections'; browse.cursors = []; reload = true;
    } else if (mode === 'list' && browse.kind === 'connections') {
      browse.kind = 'notes'; browse.cursors = []; reload = true;
    }
  }
  state.mode = mode;
  syncMode();
  try { localStorage.setItem('memento-viewer-mode', mode); } catch { /* private storage unavailable */ }
  // Reuse the same snapshot when it contains all the data for the new mode.
  if (!reload && state.data && !graphFetch && !state.data.clipped &&
      (mode === 'list' || state.data.hasLinks) && (mode !== 'explore' || state.data.nodes.length <= 300)) {
    const snapshot = state.data;
    select(null);
    dropRenderer();
    toolsForView();
    prepareMode(mode).then(() => {
      if (state.mode === mode && state.data === snapshot) renderData();
    }).catch(error => {
      if (state.mode === mode && state.data === snapshot) showState(error.message, true);
    });
  } else loadGraph();
}
$('scope').addEventListener('change', event => {
  const q = state.searchQuery;
  resetBrowse();
  clearSearch();
  state.scope = event.target.value;
  markFilters();
  if (onMap()) openMap();
  else if (graphView()) loadGraph();
  if (q) { $('q').value = q; runSearch(q); }
});
function resetCollection() {
  clearSearch();
  resetBrowse();
  browse.kind = $('collection').value;
  if (['recent','notes'].includes(browse.kind) && state.mode !== 'list') return setMode('list',true);
  loadGraph();
}
$('collection').addEventListener('change', resetCollection);
$('overview').addEventListener('click', () => {
  const home = state.mode === 'list' ? 'notes' : 'connections';
  const atHome = browse.kind === home && !browse.cursors.length && state.data?.page;
  clearSearch();
  resetBrowse();
  browse.kind = home;
  if (!atHome) {
    // A fresh overview must not inherit a neighborhood's camera or pinned positions.
    dropRenderer();
    return loadGraph();
  }
  select(null);
  toolsForView();
  $('list-view').scrollTop = 0;
  explorer?.reset();
});
const DAY = 86400000;
const today = Math.floor(Date.now() / DAY);
const dayString = day => new Date(day * DAY).toISOString().slice(0,10);
$('day').max = $('day').value = dayString(today);
$('time').max = $('time').value = String(today);
$('time').min = String(today - 365);
$('day').addEventListener('change', () => {
  if (!$('day').value || !$('day').validity.valid) return;
  const chosen = Math.floor($('day').valueAsNumber / DAY);
  $('time').min = String(Math.min(today - 365, chosen));
  $('time').value = String(chosen);
  resetCollection();
});
$('time').addEventListener('input', () => { $('day').value = dayString(+$('time').value); });
$('time').addEventListener('change', resetCollection);
$('older').addEventListener('click', () => {
  if (!state.data?.next) return;
  browse.cursors.push(state.data.next); clearSearch(); loadGraph();
});
$('newer').addEventListener('click', () => { browse.cursors.pop(); clearSearch(); loadGraph(); });
$('surprise').addEventListener('click', () => {
  const nodes = state.data.nodes.filter(n => n.id !== state.selected);
  const item = nodes[Math.floor(Math.random()*nodes.length)] || state.data.nodes[0];
  if (item) select(item.id);
});
$('path').addEventListener('click', () => {
  const picking = browse.picking;
  if (!picking && state.selected) return followFrom(browseItem(state.selected), 'path');
  closePanel();
  browse.picking = !picking;
  browse.start = browse.end = null;
  toolsForView();
  if (!picking) $('q').focus();
});
$('back').addEventListener('click', () => {
  if (browse.trail.length) browse.trail.pop();
  else if (browse.end) { browse.start = browse.end = null; }
  else if (browse.month) { browse.month = null; browse.cursors = []; }
  else if (browse.category) {
    browse.category = null;
    if (state.data?.groups) { clearSearch(); renderGroups(state.data.groups); return; }
  } else { browse.anchor = null; browse.cursors = []; }
  clearSearch(); loadGraph();
});

document.querySelectorAll('#mode button').forEach(button => button.addEventListener('click', () => setMode(button.dataset.mode)));
$('responsibility').addEventListener('change', event => { state.responsibility = event.target.value; markFilters(); loadGraph(); });
$('all').addEventListener('change', event => {
  if (state.view === 'loops') state.allCandidates = event.target.checked; else state.all = event.target.checked;
  markFilters(); graphView() && loadGraph();
});
$('panel-close').addEventListener('click', () => { map?.deselect(); select(null); });
document.addEventListener('keydown', event => {
  if (event.key !== 'Escape') return;
  if (inFlight) explorer.setFlight(false);
  else if (map?.flying()) map.setFlight(false);
  else if (!$('panel').hidden) { map?.deselect(); select(null); }
  else if (onMap() && !$('map-list').hidden) { mapView.listing = false; clearSearch(); }
});
$('tools-toggle').addEventListener('click', () => {
  if (!onMap()) return setView('map');
  state.toolsOpen = !state.toolsOpen;
  document.body.classList.toggle('simple', !state.toolsOpen);
  $('tools-toggle').setAttribute('aria-expanded', String(state.toolsOpen));
  if (state.toolsOpen) document.querySelector('#tabs [aria-pressed="true"]').focus();
});
$('map-flight').addEventListener('click', event => {
  const button = event.target.closest('[data-map-flight]');
  if (button) map?.setFlight(button.dataset.mapFlight === 'fly');
});
$('map-in').addEventListener('click', () => map?.zoom(1.7));
$('map-out').addEventListener('click', () => map?.zoom(1 / 1.7));
$('map-home').addEventListener('click', () => map?.home());
$('map-refresh').addEventListener('click', () => map?.reload());
$('map-contents').addEventListener('click', () => {
  const show = !mapView.listing;
  clearSearch();
  mapView.listing = show;
  mapList();
});
$('filters-toggle').addEventListener('click', () => {
  const open = document.querySelector('header').classList.toggle('filters-open');
  $('filters-toggle').setAttribute('aria-expanded', String(open));
});
$('legend-toggle').addEventListener('click', () => {
  const open = $('legend').classList.toggle('open');
  $('legend-toggle').setAttribute('aria-expanded', String(open));
});
$('zoom-in').addEventListener('click', () => explorer ? explorer.zoom(1.5) : state.renderer && state.renderer.getCamera().animatedZoom({duration: motion(200)}));
$('zoom-out').addEventListener('click', () => explorer ? explorer.zoom(1/1.5) : state.renderer && state.renderer.getCamera().animatedUnzoom({duration: motion(200)}));
$('zoom-fit').addEventListener('click', () => explorer ? explorer.reset() : state.renderer && state.renderer.getCamera().animatedReset({duration: motion(300)}));
$('conv-prev').addEventListener('click', () => loadConversations(Math.max(0, state.conv - PAGE)));
$('conv-next').addEventListener('click', () => loadConversations(state.conv + PAGE));
$('cand-prev').addEventListener('click', () => loadCandidates(Math.max(0, state.cand - PAGE)));
$('cand-next').addEventListener('click', () => loadCandidates(state.cand + PAGE));
$('cand-search').addEventListener('submit', event => { event.preventDefault(); state.candQuery = $('cand-q').value.trim(); loadCandidates(0); });
try {
  const saved = localStorage.getItem('memento-viewer-mode');
  if (saved === 'list' || saved === 'graph' || saved === 'explore') state.mode = saved;
} catch { /* storage unavailable: use the default list mode */ }
for (const button of document.querySelectorAll('#mode button')) button.setAttribute('aria-pressed', String(button.dataset.mode === state.mode));
setView('map');
