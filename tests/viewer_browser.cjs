// Optional browser regression test. All network replies are synthetic, including on failure.
const assert = require('node:assert/strict');
const path = require('node:path');
const test = require('node:test');
const {chromium} = require('playwright-core');
const explorerSource = require('node:fs').readFileSync(path.join(__dirname, '../src/memento/ui/explore.js'), 'utf8');

// Everything that is not the map waits behind Tools.
async function openLists(page) {
  await page.click('#tools-toggle');
  await page.click('[data-view=memories]');
}

test('memory browsing, delayed search, scope changes and spatial navigation', async t => {
  const browser = await chromium.launch({executablePath: process.env.CHROMIUM || '/usr/bin/chromium'});
  t.after(() => browser.close());
  const page = await browser.newPage({reducedMotion: 'reduce'});
  page.setDefaultTimeout(5000);
  const errors = [], requests = [];
  page.on('pageerror', error => errors.push(error.message));
  const nodes = ['Catalog launch', 'Supply plan', 'Shipping'].map((label, i) => ({
    id: String(i), label, type: 'project', scope: ['personal'], at: '2026-10-01T08:00:00Z'
  }));
  const edges = [{id: 'e', src: '0', dst: '1', rel: 'supports'}];
  const gate = Promise.withResolvers();
  await page.route('**/*', async route => {
    const {pathname, searchParams} = new URL(route.request().url());
    requests.push(pathname);
    if (pathname === '/ui/' || pathname.startsWith('/ui/static/')) {
      const file = pathname === '/ui/' ? 'index.html' : pathname.slice('/ui/static/'.length);
      return route.fulfill({path: path.join(__dirname, '../src/memento/ui', file)});
    }
    if (pathname.endsWith('/search')) {
      if (searchParams.has('scope')) return route.fulfill({status: 503, json: {detail: 'offline'}});
      return route.fulfill({json: {results: [{...nodes[0], label: 'First scope only'}]}});
    }
    if (pathname.endsWith('/discover')) {
      await gate.promise;
      if (searchParams.get('kind') === 'path') {
        return route.fulfill({json: {nodes: nodes.slice(0, 2), edges, path: ['0', '1']}});
      }
      return route.fulfill({json: {nodes, edges}});
    }
    if (pathname.endsWith('/graph')) return route.fulfill({json: {nodes, edges}});
    if (pathname.includes('/node/')) {
      const item = nodes.find(n => n.id === pathname.split('/').pop());
      return route.fulfill({json: {...item, text: item.label, links: []}});
    }
    if (pathname.includes('/history/')) return route.fulfill({json: {versions: []}});
    return route.abort();
  });
  await page.goto('https://viewer.invalid/ui/');
  const visible = selector => page.locator(selector).first().waitFor();
  await openLists(page);
  await visible('#state');
  assert(!requests.some(url => /vendor|worker|explore\.js/.test(url)));
  assert(!/null/.test(await page.innerText('#state')));
  await page.fill('#q', 'catalog');
  await page.press('#q', 'Enter');
  await visible('text=First scope only');
  gate.resolve();
  await page.selectOption('#scope', 'professional');
  await visible('text=Search failed: offline');
  assert.equal(await page.getByText('First scope only').count(), 0);
  await page.fill('#q', '');
  await page.selectOption('#scope', '');
  await visible('.memories li');
  await page.getByRole('button', {name:'Find path', exact:true}).click();
  await page.locator('.memories li').first().click();
  assert.equal(await page.innerText('#trail'), 'Choose a destination memory');
  await page.getByRole('button', {name:'Cancel path search'}).click();
  assert.equal(await page.innerText('#trail'), '');
  await page.click('#path');
  await page.locator('.memories li').first().click();
  await page.locator('.memories li').nth(1).click();
  await visible('.predicate');
  await page.click('#back');
  await page.click('[data-mode=explore]');
  const canvas = page.locator('#canvas canvas');
  await canvas.waitFor();
  await canvas.press('ArrowRight');
  await canvas.press('Enter');
  await visible('#back');
  await visible('#panel');
  await page.getByRole('button', {name:'Overview'}).click();
  await page.waitForFunction(() => state.data?.page && !state.data.near && !!explorer);
  assert(await page.locator('#panel').isHidden());
  assert(await page.locator('#back').isHidden());
  assert.equal(await page.inputValue('#collection'), 'connections');
  await page.setViewportSize({width: 320, height: 720});
  await page.click('#filters-toggle');
  await page.selectOption('#scope','professional');
  await page.click('#filters-toggle');
  await canvas.waitFor();
  await page.click('#path');
  await page.fill('#q','catalog');
  await page.click('#overview');
  assert.equal(await page.inputValue('#scope'), 'professional');
  assert.equal(await page.inputValue('#q'), '');
  assert.equal(await page.innerText('#path'), 'Find path');
  await page.click('[data-mode=list]');
  await visible('.memories li');
  assert(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  assert.deepEqual(errors, []);
});

test('attachment bursts cannot turn maps into disconnected filenames', async t => {
  const browser = await chromium.launch({executablePath: process.env.CHROMIUM || '/usr/bin/chromium',
    args: ['--enable-unsafe-swiftshader']});
  t.after(() => browser.close());
  const page = await browser.newPage({reducedMotion: 'reduce', viewport: {width: 1280, height: 800}});
  page.setDefaultTimeout(6000);
  const errors = [];
  page.on('pageerror', e => errors.push(e.message));
  const nodes = Array.from({length: 60}, (_, i) => ({id:'n'+i, type:'project', scope:['personal'],
    label:'Sourcing and production for the new catalogue in the home studio '+i}));
  const edges = nodes.slice(1).map((node,i) => ({id:'e'+i, src:node.id, dst:nodes[Math.floor(i/6)].id, rel:'supports'}));
  const files = nodes.map((node,i) => ({...node,type:'media',label:String(i).padStart(64,'a')+'.png',at:'2026-11-03T08:30:00Z'}));
  await page.route('**/*', route => {
    const {pathname,searchParams:q} = new URL(route.request().url());
    if (pathname === '/ui/static/explore.js') {
      const body = explorerSource.replace('return {update, reset, zoom, setFlight, destroy};',
        'window.mapProbe = () => ({hover, labels:labelHits.map(({i,x,y,w,h}) => [i,x,y,w,h])}); $&');
      return route.fulfill({contentType:'text/javascript', body});
    }
    if (pathname === '/ui/' || pathname.startsWith('/ui/static/')) {
      const file = pathname === '/ui/' ? 'index.html' : pathname.slice('/ui/static/'.length);
      return route.fulfill({path:path.join(__dirname,'../src/memento/ui',file)});
    }
    if (!pathname.endsWith('/discover')) return route.abort();
    if (q.get('kind') === 'library' && !q.has('category')) {
      return route.fulfill({json:{groups:[{type:'media',month:'2026-11',count:90000},
        {type:'project',month:'2026-10',count:408}]}});
    }
    return route.fulfill({json:q.get('kind')==='connections' ? {nodes,edges} : {nodes:files,edges:[]}});
  });
  await page.goto('https://viewer.invalid/ui/');
  await openLists(page);
  await page.locator('.memories li').first().waitFor();
  assert.equal(await page.locator('.memories li').count(),60);
  assert(!/a{20}/.test(await page.innerText('#list-view')));
  await page.click('[data-mode=graph]');
  await page.waitForFunction(() => state.graph?.size === 59);
  assert.equal(await page.inputValue('#collection'),'connections');
  await page.click('[data-mode=explore]');
  await page.waitForFunction(() => !!explorer && state.data.edges.length === 59);
  const canvas = page.locator('#canvas canvas');
  const frame = () => canvas.evaluate(c => c.toDataURL());
  await page.waitForFunction(() => window.mapProbe?.().labels.length);
  const labels = await page.evaluate(() => mapProbe().labels);
  const [target,x,y,w,h] = labels[0];
  const box = await canvas.boundingBox();
  await page.mouse.move(box.x+x+w/2, box.y+y+h/2);
  await page.waitForFunction(i => mapProbe().hover === i, target);
  await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  await page.mouse.move(box.x+x+w/2+1, box.y+y+h/2);
  assert.deepEqual(await page.evaluate(() => mapProbe()), {hover:target, labels}, 'hover must keep hit targets fixed');
  await page.click('[data-flight=fly]');
  assert(await page.locator('#flight-hint').isVisible());
  assert(await canvas.evaluate(c => c === document.activeElement));
  const entry = await frame();
  await canvas.press('w');
  await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  assert((await frame()) !== entry, 'moving changes the view');
  await page.click('#overview');
  assert.equal(await page.getAttribute('[data-flight=orbit]', 'aria-pressed'), 'true');
  await page.click('[data-flight=fly]');
  await canvas.press('Escape');
  assert.equal(await page.getAttribute('[data-flight=orbit]', 'aria-pressed'), 'true');
  assert(await page.locator('#flight-hint').isHidden());
  await page.click('[data-flight=fly]');
  await page.click('#zoom-fit');
  assert.equal(await page.getAttribute('[data-flight=orbit]', 'aria-pressed'), 'true');
  await page.click('[data-flight=fly]');
  await page.selectOption('#collection','library');
  await page.waitForFunction(() => state.data?.total === 90408);
  assert(await page.locator('#flight').isHidden());
  assert(await page.locator('#flight-hint').isHidden());
  await page.click('[data-mode=list]');
  await page.locator('.memories li').first().click();
  await page.locator('.memories li').first().click();
  await page.waitForFunction(() => state.data?.nodes.length === 60);
  assert(!/a{20}/.test(await page.innerText('#list-view')));
  await page.click('#back');
  await page.waitForFunction(() => state.data?.total === 90000);
  await page.click('#back');
  await page.waitForFunction(() => state.data?.total === 90408);
  assert.deepEqual(errors, []);
});

function loadLayout() {
  // Exercise the actual layout without exposing private coordinates in the viewer API.
  const sandbox = {window:{}};
  require('node:vm').runInNewContext(explorerSource.replace('window.createExplorer =', 'window.layout = layout; window.createExplorer ='), sandbox);
  return sandbox.window.layout;
}

// A made-up map of any size: 40 children per cluster, every memory linked to the next one.
function world(total, rev = 'one') {
  const nameOf = i => `Memory ${i} about a synthetic garden plan with enough words to need several lines`;
  const known = new Map();
  const group = (lo, hi, parent, name) => {
    const at = {key: known.size, lo, hi, parent, name, children: null};
    known.set(at.key, at);
    return at;
  };
  group(0, total, null, 'All memories');
  const open = at => at.children ??= (() => {
    const size = at.hi - at.lo, parts = size <= 40 ? size : Math.min(40, Math.ceil(size / 40));
    return Array.from({length: parts}, (_, k) => {
      const lo = at.lo + Math.floor(k * size / parts), hi = at.lo + Math.floor((k + 1) * size / parts);
      return size <= 40 ? lo : group(lo, hi, at.key, `Topic ${lo}`);
    });
  })();
  // Where a link that leaves the group ends: in the nearest group around both ends.
  const beyond = (at, i) => {
    if (i < 0 || i >= total) return null;
    while (i < at.lo || i >= at.hi) at = known.get(at.parent);
    return at.children.find(c => c.lo <= i && i < c.hi).key;
  };
  const reply = at => {
    const children = open(at), leaf = typeof children[0] === 'number', id = c => leaf ? 'm' + c : c.key;
    return {key: at.key, parent: at.parent, label: at.name, count: at.hi - at.lo,
      outside: [[id(children[0]), beyond(at, at.lo - 1), 1], [id(children.at(-1)), beyond(at, at.hi), 1]].filter(link => link[1] !== null),
      children: children.map(c => leaf ? {id: 'm' + c, type: 'knowledge', label: nameOf(c), at: '2026-01-01', count: 1, inside: 0, links: 2}
        : {key: c.key, type: 'person', label: c.name, count: c.hi - c.lo, inside: c.hi - c.lo - 1, links: c.hi - c.lo}),
      links: children.slice(1).map((c, i) => [id(children[i]), id(c), 1])};
  };
  return {nameOf, answer(query) {
    let list;
    if (query.has('at')) {
      const i = Number(query.get('at').slice(1));
      list = [known.get(0)];
      while (typeof open(list.at(-1))[0] !== 'number') list.push(list.at(-1).children.find(c => c.lo <= i && i < c.hi));
    } else list = (query.get('group') || '0').split(',').map(key => known.get(Number(key)));
    return {rev, newer: false, memories: total, links: total - 1, groups: list.map(reply)};
  }};
}
// The page over intercepted replies. `hold` can delay or replace a map reply.
async function mapPage(t, options = {}, clock = false) {
  const browser = await chromium.launch({executablePath: process.env.CHROMIUM || '/usr/bin/chromium'});
  t.after(() => browser.close());
  const context = await browser.newContext({reducedMotion: 'reduce', viewport: {width: 1280, height: 800}, ...options});
  const page = await context.newPage();
  if (clock) await page.clock.install();
  page.setDefaultTimeout(6000);
  const it = {page, errors: [], requests: [], world: world(60000), hold: null};
  page.on('pageerror', error => it.errors.push(error.message));
  await page.route('**/*', async route => {
    const {pathname, searchParams: q} = new URL(route.request().url());
    if (pathname === '/ui/' || pathname.startsWith('/ui/static/')) {
      it.requests.push(pathname);
      const file = pathname === '/ui/' ? 'index.html' : pathname.slice('/ui/static/'.length);
      return route.fulfill({path: path.join(__dirname, '../src/memento/ui', file)});
    }
    it.requests.push(pathname + '?' + q);
    if (pathname.endsWith('/map')) {
      const own = it.hold && await it.hold(q);
      return route.fulfill(own || {json: it.world.answer(q)}).catch(() => {});
    }
    if (pathname.endsWith('/search')) return route.fulfill({json: {results: [{id: 'm41234', type: 'knowledge', label: 'Found garden plan'}]}});
    if (pathname.includes('/node/')) {
      const id = pathname.split('/').pop(), after = Number(q.get('links_after') || 0);
      return route.fulfill({json: {id, type: 'knowledge', scope: ['personal'], version: 7, text: it.world.nameOf(id.slice(1)), links_total: 450,
        links_next: after < 400 ? after + 200 : null, links: Array.from({length: Math.min(200, 450 - after)}, (_, i) =>
          ({id: 'm' + (after + i), rel: 'relates_to', label: `Linked ${after + i}`, outgoing: i % 2 === 0}))}});
    }
    if (pathname.includes('/history/')) return route.fulfill({json: {versions: []}});
    if (pathname.endsWith('/graph') || pathname.endsWith('/discover')) {
      return route.fulfill({json: {nodes: [], edges: [], total_nodes: 0, total_edges: 0,
        loops: {open: 0, deferred: 0, unresolved: 0, items: [], candidates: {total: 0, items: []}}}});
    }
    return route.fulfill({status: 503, json: {detail: 'offline'}});
  });
  // Two frames first: a camera move is applied on the next frame, and may then ask for more clusters.
  it.settled = async () => {
    await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    await page.waitForFunction(() => map && map.stats().marks && !map.stats().pending && !map.stats().moving);
  };
  it.stats = () => page.evaluate(() => map.stats());
  it.find = kind => page.evaluate(inFront, kind);
  it.tap = async kind => {
    const at = await it.find(kind), box = await page.locator('#map canvas').boundingBox();
    await (options.hasTouch ? page.touchscreen.tap(box.x + at.x, box.y + at.y) : page.mouse.click(box.x + at.x, box.y + at.y));
    await it.settled();
  };
  await page.goto('https://viewer.invalid/ui/');
  return it;
}
// The most central cluster or memory that nothing nearer covers and no control hides.
function inFront(kind) {
  const all = map.stats().at.filter(c => !c.open && c.alpha > 0.5);
  return all.filter(c => typeof c.id === (kind === 'memory' ? 'string' : 'number') && c.r > 8 && c.y > 70 && c.y < innerHeight - 190 && c.x > 60 && c.x < innerWidth - 90
    && !all.some(o => o.depth < c.depth && Math.hypot(o.x - c.x, o.y - c.y) < o.r + 3))
    .sort((a, b) => Math.hypot(a.x - innerWidth / 2, a.y - innerHeight / 2) - Math.hypot(b.x - innerWidth / 2, b.y - innerHeight / 2))[0];
}

test('the opening page is one map of every memory, down to a single one and back', async t => {
  const it = await mapPage(t), {page} = it;
  await it.settled();
  assert.equal(await page.innerText('#map-status'), '60,000 memories · 59,999 connections');
  // Only memories and connections: nothing technical is shown, fetched or loaded.
  assert(!/version|evidence|scope:|processing|unprocessed|loops|behaviors|\bid\b/i.test(await page.innerText('body')));
  for (const selector of ['#tabs', '#mode', '#browse', '#all-control', '#panel', '#graph-view']) assert(await page.locator(selector).isHidden(), selector);
  assert(!it.requests.some(url => /history|graph|discover|status|vendor|explore|worker/.test(url)), it.requests.join('\n'));
  for (let depth = 0; depth < 4 && !await it.find('memory'); depth++) {
    await it.tap('cluster');
    // Every connection is in view exactly once, as a line or inside a closed cluster.
    assert.equal((await it.stats()).hidden, 0);
  }
  await it.tap('memory');
  await page.locator('#map-links li').first().waitFor();
  const panel = await page.innerText('#panel');
  assert.match(panel, /Memory \d+ about a synthetic garden plan/);
  assert.match(panel, /450 connections/i);
  assert(!/relates_to|version|personal|m\d|Knowledge/.test(panel), panel);
  // Every connection is listed, in steps that never pile up.
  await page.getByRole('button', {name: 'Next'}).click();
  await page.locator('text=Linked 200').waitFor();
  await page.getByRole('button', {name: 'Next'}).click();
  await page.locator('text=Linked 449').waitFor();
  assert.equal(await page.locator('#map-links li').count(), 50);
  await page.getByRole('button', {name: 'Previous'}).click();
  await page.locator('text=Linked 200').waitFor();
  assert(!it.requests.some(url => url.includes('/history/')));
  await page.click('.technical summary');
  await page.locator('.technical code').first().waitFor();
  assert(it.requests.some(url => url.includes('/history/')));
  // Back out with the keyboard, one level at a time.
  const canvas = page.locator('#map canvas');
  await page.click('#panel-close');
  for (let i = 0; i < 6 && (await it.stats()).focus !== 'All memories'; i++) { await canvas.press('Escape'); await it.settled(); }
  assert.equal((await it.stats()).focus, 'All memories');
  await canvas.press('ArrowRight');
  await canvas.press('Enter');
  await page.waitForFunction(() => map.stats().focus !== 'All memories');
  await canvas.press('0');
  await page.waitForFunction(() => map.stats().focus === 'All memories');
  // The wheel zooms on the spot under the pointer.
  const box = await canvas.boundingBox(), before = await it.find('cluster');
  await page.mouse.move(box.x + before.x, box.y + before.y);
  await page.mouse.wheel(0, -200);
  await page.waitForFunction(([id, depth]) => map.stats().at.some(c => c.id === id && c.depth < depth), [before.id, before.depth / 1.3]);
  const after = (await it.stats()).at.find(c => c.id === before.id);
  assert(Math.hypot(after.x - before.x, after.y - before.y) < 1.5);
  // Search goes straight to a memory on the same map.
  await page.fill('#q', 'garden');
  await page.press('#q', 'Enter');
  await page.locator('#map-list li', {hasText: 'Found garden plan'}).click();
  await page.locator('text=Memory 41234 about').waitFor();
  await it.settled();
  const found = (await it.stats()).at.find(c => c.id === 'm41234'), list = await page.locator('#map-list').boundingBox();
  assert(found.r > 30 && found.x - found.r > list.x + list.width - box.x, 'the memory is large and clear of the results');
  // Every other tool is one step away, and leaving drops the map.
  await page.click('#tools-toggle');
  for (const view of ['memories', 'behaviors', 'loops', 'unprocessed', 'processing']) {
    await page.click(`#tabs [data-view=${view}]`);
    assert(await page.locator('#map-view').isHidden());
    assert.equal(await page.locator('#map canvas').count(), 0);
    assert.equal(await page.getAttribute(`#tabs [data-view=${view}]`, 'aria-pressed'), 'true');
  }
  await page.click('#tools-toggle');
  await it.settled();
  assert(await page.locator('#tabs').isHidden());
  assert.deepEqual(it.errors, []);
});

// Turn the view with real pointer drags of 0.007 radians per pixel.
async function drag(page, dx, dy, steps = 6) {
  const box = await page.locator('#map canvas').boundingBox(), x = box.x + box.width / 2, y = box.y + box.height / 2;
  while (Math.abs(dx) > 1e-3 || Math.abs(dy) > 1e-3) {
    const a = Math.max(-300, Math.min(300, dx)), b = Math.max(-200, Math.min(200, dy));
    await page.mouse.move(x - a / 2, y - b / 2);
    await page.mouse.down();
    await page.mouse.move(x + a / 2, y + b / 2, {steps});
    await page.mouse.up();
    dx -= a; dy -= b;
  }
}

test('the map is a real volume: turning it moves near and far memories apart', async t => {
  const it = await mapPage(t), {page} = it;
  await it.settled();
  const start = await it.stats();
  assert(start.marks > 300 && start.marks <= 1000, `the first view already shows ${start.marks} spheres`);
  for (const axis of [0, 1, 2]) {
    const values = start.at.map(c => c.p[axis]);
    assert(Math.max(...values) - Math.min(...values) > 0.7, `spread on axis ${axis}`);
  }
  await drag(page, 60, 0);
  await it.settled();
  const turned = await it.stats(), moved = {near: [], far: []};
  assert(Math.abs(turned.cam.yaw - start.cam.yaw) > 0.3 && turned.cam.d === start.cam.d);
  for (const c of turned.at) {
    const was = start.at.find(o => o.id === c.id);
    if (!was) continue;
    assert.deepEqual(c.p, was.p, 'only the camera moved');
    if (was.depth < start.cam.d - 0.25) moved.near.push(c.x - was.x);
    if (was.depth > start.cam.d + 0.25) moved.far.push(c.x - was.x);
  }
  const mean = list => list.reduce((a, b) => a + b, 0) / list.length;
  assert(mean(moved.near) > 20 && mean(moved.far) < -10, `near ${mean(moved.near)} px, far ${mean(moved.far)} px`);
  // The same spheres look smaller when they are farther away.
  const same = start.at.filter(c => !c.open).map(c => [c, turned.at.find(o => o.id === c.id)]).filter(([a, b]) => b && b.depth > a.depth * 1.15);
  assert(same.length > 10 && same.every(([a, b]) => b.r < a.r));
  // The same map version puts everything back in the same places, on any screen.
  const places = async () => new Map((await it.stats()).at.map(c => [c.id, c.p])), known = await places();
  for (const size of [{width: 1280, height: 800}, {width: 390, height: 844}]) {
    await page.setViewportSize(size);
    await page.reload();
    await it.settled();
    const same = [...await places()].filter(([id]) => known.has(id));
    assert(same.length > 40);
    for (const [id, p] of same) assert.deepEqual(p, known.get(id));
  }
  assert.deepEqual(it.errors, []);
});

test('a nearer memory covers a farther one, from either side', async t => {
  const it = await mapPage(t), {page} = it;
  const child = (id, type) => ({id, type, label: id, at: '2026-01-01', count: 1, inside: 0, links: 1});
  it.hold = async () => ({json: {rev: 'pair', newer: false, memories: 2, links: 1, groups: [{key: 0, parent: null, label: 'All memories', count: 2,
    children: [child('red', 'decision'), child('blue', 'knowledge')], links: [['red', 'blue', 1]], outside: []}]}});
  await page.reload();
  await it.settled();
  const at = async id => (await it.stats()).at.find(c => c.id === id);
  for (const [front, rear] of [['red', 'blue'], ['blue', 'red']]) {
    const [a, b, {cam}] = [await at(front), await at(rear), await it.stats()];
    const [x, y, z] = a.p.map((v, i) => v - b.p[i]), long = Math.hypot(x, y, z);
    const yaw = Math.atan2(Math.sin(Math.atan2(x, z) - cam.yaw), Math.cos(Math.atan2(x, z) - cam.yaw));
    await drag(page, -yaw / 0.007, (Math.asin(y / long) - cam.pitch) / 0.007);
    await it.settled();
    const [near, far] = [await at(front), await at(rear)];
    assert(near.depth < far.depth && Math.hypot(near.x - far.x, near.y - far.y) < 3, 'they line up');
    const pixel = await page.evaluate(({x, y}) => [...document.querySelector('#map canvas').getContext('2d')
      .getImageData(Math.round(x * devicePixelRatio), Math.round(y * devicePixelRatio), 1, 1).data], far);
    assert(front === 'red' ? pixel[0] > pixel[2] + 40 : pixel[2] > pixel[0] + 40, `${front} in front shows ${pixel}`);
    const box = await page.locator('#map canvas').boundingBox();
    await page.mouse.move(box.x + near.x, box.y + near.y);
    await page.waitForFunction(id => map.stats().hover === id, front);
  }
  assert.deepEqual(it.errors, []);
});

test('flying travels through the map and loads what comes near', async t => {
  const it = await mapPage(t), {page} = it;
  await it.settled();
  const canvas = page.locator('#map canvas'), gap = (a, b) => Math.hypot(a.eye.x - b.eye.x, a.eye.y - b.eye.y, a.eye.z - b.eye.z);
  assert(await page.locator('#map-hint').isHidden());
  await page.click('[data-map-flight=fly]');
  await it.settled();
  assert(await page.locator('#map-hint').isVisible());
  assert.equal(await page.getAttribute('[data-map-flight=fly]', 'aria-pressed'), 'true');
  assert.equal(await page.getAttribute('#map-in', 'aria-label'), 'Move forward');
  // Looking around turns the head only.
  const before = await it.stats();
  await drag(page, 80, 20);
  await it.settled();
  const looked = await it.stats();
  assert(gap(before, looked) < 1e-9 && Math.abs(looked.cam.yaw - before.cam.yaw) > 0.4);
  await drag(page, -80, -20);
  // Moving goes where the camera looks and opens clusters on the way.
  const asked = it.requests.length;
  await canvas.focus();
  await page.keyboard.down('w');
  await page.waitForFunction(() => map.stats().at.some(c => typeof c.id === 'string'), null, {timeout: 15000});
  await page.keyboard.up('w');
  await it.settled();
  const inside = await it.stats();
  assert(gap(looked, inside) > 0.2, 'the camera travelled');
  assert(it.requests.slice(asked).some(url => /map\?.*group=/.test(url)), 'nearby clusters were loaded');
  assert(inside.groups <= 48 && inside.open <= 16);
  await page.mouse.wheel(0, 200);
  await it.settled();
  const backed = await it.stats();
  assert(gap(inside, backed) > 1e-4 && backed.flying);
  // Escape returns to orbit without moving the picture, and only then leaves the cluster.
  await canvas.press('Escape');
  await it.settled();
  const orbit = await it.stats();
  assert(!orbit.flying && gap(backed, orbit) < 1e-9);
  assert(await page.locator('#map-hint').isHidden());
  await canvas.press('0');
  await it.settled();
  assert(Math.abs((await it.stats()).cam.d - (await page.evaluate(() => (map.home(), map.stats().cam.d)))) < 1e-9);
  assert.equal((await it.stats()).focus, 'All memories');
  assert.deepEqual(it.errors, []);
});

test('with motion allowed the camera travels, coasts and stops', async t => {
  const it = await mapPage(t, {reducedMotion: 'no-preference'}), {page} = it;
  await it.settled();
  // A slow machine may hold the pointer still before release; then there is nothing to continue.
  let coasted = 0;
  for (let i = 0; i < 5 && coasted < 0.05; i++) {
    await drag(page, 90, 0);
    const released = (await it.stats()).cam.yaw;
    await it.settled();
    coasted = released - (await it.stats()).cam.yaw;
  }
  assert(coasted > 0.05 && coasted < 2, `turned on by ${coasted} after release`);
  const path = await page.evaluate(async () => {
    const seen = [];
    map.goTo('m41234');
    const next = () => new Promise(resolve => requestAnimationFrame(resolve));
    for (let i = 0; i < 400; i++) {
      await next();
      const {cam, moving, pending, at, groups, open} = map.stats();
      seen.push({d: cam.d, x: cam.x, groups, open});
      if (i > 5 && !moving && !pending && at.some(c => c.id === 'm41234')) break;
    }
    return seen;
  });
  const steps = new Set(path.map(p => p.d.toPrecision(6)));
  assert(steps.size > 12, `${steps.size} steps on the way`);
  assert(path.every(p => p.groups <= 48 && p.open <= 16));
  assert((await it.stats()).at.some(c => c.id === 'm41234' && c.r > 30));
  await page.click('#map-home');
  await it.settled();
  assert.equal((await it.stats()).focus, 'All memories');
  assert.deepEqual(it.errors, []);
});

test('a map view never outlives its scope or version', async t => {
  const it = await mapPage(t), {page} = it;
  await it.settled();
  // A reply for the previous scope arrives after the switch.
  const gate = Promise.withResolvers();
  const late = world(50, 'late');
  it.hold = async q => q.get('scope') === 'personal' ? (await gate.promise, {json: late.answer(q)}) : null;
  await page.selectOption('#scope', 'personal');
  await page.waitForFunction(() => map.stats().marks === 0, null, {timeout: 2000});
  await page.selectOption('#scope', 'professional');
  await it.settled();
  gate.resolve();
  await page.waitForTimeout(150);
  assert.equal((await it.stats()).rev, 'one');
  assert.match(await page.innerText('#map-status'), /^60,000/);
  assert(it.requests.some(url => url.includes('scope=professional')));
  // Something shown was forgotten: the old view goes at once and a fresh one replaces it.
  await it.tap('cluster');
  const fresh = world(300, 'two');
  it.hold = async q => q.get('rev') === 'one' ? {status: 409, json: {detail: 'The map changed. Reload it.'}} : {json: fresh.answer(q)};
  await page.evaluate(() => map.goTo('m5'));
  await page.waitForFunction(() => map.stats().rev === 'two');
  await it.settled();
  assert.match(await page.innerText('#map-status'), /^300 memories/);
  // Additions only offer an update; the view stays until it is asked for.
  it.hold = async q => ({json: {...fresh.answer(q), newer: Boolean(q.get('rev'))}});
  await page.evaluate(() => map.goTo('m7'));
  await page.locator('#map-refresh').waitFor();
  const added = world(301, 'three');
  it.hold = async q => ({json: added.answer(q)});
  await page.click('#map-refresh');
  await page.waitForFunction(() => map.stats().rev === 'three');
  assert(await page.locator('#map-refresh').isHidden());
  // Lost connection: say so, keep what is there, and recover on request.
  it.hold = async () => ({status: 503, json: {detail: 'offline'}});
  await page.evaluate(() => map.goTo('m9'));
  await page.locator('#map-state button').waitFor();
  assert.match(await page.innerText('#map-state'), /Could not load the map/);
  it.hold = null;
  it.world = added;
  await page.click('#map-state button');
  await it.settled();
  assert(await page.locator('#map-state').isHidden());
  // A result that left the scope says so, even before the first load, and the map stays usable.
  it.hold = async q => q.get('at') === 'm1' ? {status: 404, json: {detail: 'Memory not found in this scope'}} : null;
  for (const early of [false, true]) {
    await page.evaluate(early => { if (early) map.show(''); map.goTo('m1'); }, early);
    await page.locator('text=This memory is not in the selected scope').waitFor();
    await it.settled();
    assert.equal(await page.evaluate(() => state.view), 'map');
  }
  await page.waitForTimeout(1050);
  await it.tap('cluster');
  assert(await page.locator('#map-state').isHidden());
  assert((await it.stats()).open > 1);
  // A service without a map keeps its lists.
  it.hold = async () => ({status: 404, json: {detail: 'Not Found'}});
  await page.reload();
  await page.waitForFunction(() => state.view === 'memories' && state.legacy);
  assert(await page.locator('#tools-toggle').isHidden());
  assert.deepEqual(it.errors, []);
});

test('an idle map drops a forgotten memory within about a minute', async t => {
  const it = await mapPage(t, {}, true), {page} = it;
  await it.settled();
  await page.fill('#q', 'garden');
  await page.press('#q', 'Enter');
  await page.locator('#map-list li', {hasText: 'Found garden plan'}).waitFor();
  await page.evaluate(() => map.goTo('m5'));
  await page.locator('#map-links li').first().waitFor();
  const fresh = world(300, 'two');
  it.hold = async q => q.get('rev') === 'one' ? {status: 409, json: {detail: 'The map changed. Reload it.'}} : {json: fresh.answer(q)};
  await page.clock.runFor(40000);
  assert.equal((await it.stats()).rev, 'one');
  await page.clock.runFor(26000);
  await page.waitForFunction(() => map.stats().rev === 'two');
  assert(await page.locator('#panel').isHidden(), 'the forgotten memory is no longer shown');
  assert.equal(await page.locator('#map-list li').count(), 0, 'old search results were dropped too');
  assert.deepEqual(it.errors, []);
});

test('the map works by touch on a small phone', async t => {
  const it = await mapPage(t, {viewport: {width: 320, height: 640}, isMobile: true, hasTouch: true}), {page} = it;
  await it.settled();
  const fits = () => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth);
  assert(await fits());
  const session = await page.context().newCDPSession(page), box = await page.locator('#map canvas').boundingBox();
  const start = await it.stats(), y = box.y + box.height / 2;
  const touch = (type, gap) => session.send('Input.dispatchTouchEvent', {type, touchPoints: gap ? [{x: 160 - gap, y, id: 1}, {x: 160 + gap, y, id: 2}] : []});
  await touch('touchStart', 20);
  for (const gap of [30, 45, 60, 80, 100]) await touch('touchMove', gap);
  await touch('touchEnd');
  await it.settled();
  // The sphere between the fingers comes closer by about as much as they spread.
  const near = await it.stats(), off = c => Math.max(0, Math.hypot(c.x - 160, c.y - box.height / 2) - c.r);
  const spot = start.at.filter(c => !c.open && c.alpha > 0.5).sort((a, b) => off(a) - off(b) || a.depth - b.depth)[0];
  const away = s => Math.hypot(s.eye.x - spot.p[0], s.eye.y - spot.p[1], s.eye.z - spot.p[2]);
  assert(away(near) < away(start) / 3, `pinch ${away(start)} to ${away(near)}`);
  assert(await page.locator('#panel').isHidden(), 'a pinch is not a tap');
  // In flight one finger looks around on the spot and a pinch travels.
  await page.click('[data-map-flight=fly]');
  await it.settled();
  const gap = (a, b) => Math.hypot(a.eye.x - b.eye.x, a.eye.y - b.eye.y, a.eye.z - b.eye.z), flying = await it.stats();
  const finger = (type, x) => session.send('Input.dispatchTouchEvent', {type, touchPoints: x ? [{x, y, id: 1}] : []});
  await finger('touchStart', 120);
  for (const x of [140, 170, 200]) await finger('touchMove', x);
  await finger('touchEnd');
  await it.settled();
  const looked = await it.stats();
  assert(gap(flying, looked) < 1e-9 && Math.abs(looked.cam.yaw - flying.cam.yaw) > 0.2, 'one finger turns the head');
  await touch('touchStart', 20);
  for (const gap of [30, 45, 60]) await touch('touchMove', gap);
  await touch('touchEnd');
  await it.settled();
  assert(gap(looked, await it.stats()) > near.cam.d * 0.05, 'a pinch travels');
  await page.click('[data-map-flight=orbit]');
  await page.click('#map-home');
  await it.settled();
  await page.click('#map-contents');
  for (let depth = 0; depth < 5 && await page.locator('#map-list li .meta').count(); depth++) {
    await page.locator('#map-list li').first().click();
    await it.settled();
    await page.click('#map-contents');
    assert(await fits());
  }
  await page.locator('#map-list li').first().click();
  await page.locator('#map-links li').first().waitFor();
  assert(await fits());
  await page.click('#panel-close');
  await page.click('#tools-toggle');
  await page.locator('[data-view=processing]').waitFor();
  assert(await fits());
  assert.deepEqual(it.errors, []);
});

// MEMENTO_MAP_URL points this at the synthetic server in viewer_map_tests.rs instead.
test('200 trips across the map stay within fixed limits', async t => {
  const it = await mapPage(t), {page} = it;
  const live = process.env.MEMENTO_MAP_URL;
  if (live) { await page.unroute('**/*'); await page.goto(live); }
  await it.settled();
  const session = await page.context().newCDPSession(page), heaps = [], peak = {groups: 0, open: 0, marks: 0, lines: 0};
  for (let trip = 1; trip <= 200; trip++) {
    const id = (live ? 'memory' : 'm') + trip * 7919 % 50000;
    const seen = await page.evaluate(async ([id, trip]) => {
      await map.goTo(id);
      if (map.stats().groups > 48) throw new Error('cache exceeded its bound before drawing ' + id);
      const next = () => new Promise(resolve => requestAnimationFrame(resolve));
      do await next(); while (map.stats().pending);
      const near = map.stats();
      if (!near.at.some(c => c.id === id && c.r > 30)) throw new Error('not reached ' + id);
      if (trip % 4 === 0) { map.home(); do await next(); while (map.stats().pending); }
      const far = map.stats();
      return Object.fromEntries(['groups', 'open', 'marks', 'lines'].map(key => [key, Math.max(near[key], far[key])]));
    }, [id, trip]);
    for (const key in peak) peak[key] = Math.max(peak[key], seen[key]);
    if (trip % 50 === 0) {
      await page.evaluate(() => map.home());
      await it.settled();
      await session.send('HeapProfiler.collectGarbage');
      heaps.push(Math.round((await session.send('Runtime.getHeapUsage')).usedSize / 1024));
    }
  }
  t.diagnostic(`heap after 50/100/150/200 trips: ${heaps.join(', ')} KB; most held at once: ${JSON.stringify(peak)}`);
  assert(peak.groups <= 48 && peak.open <= 16 && peak.marks <= 1000 && peak.lines <= 1500, JSON.stringify(peak));
  assert(heaps[3] < heaps[1] * 1.15 + 512, `heap keeps growing: ${heaps} KB`);
  assert.deepEqual(it.errors, []);
});

test('disconnected pairs occupy the interior of the 3D map', () => {
  const nodes = Array.from({length:200}, (_, i) => ({id:'test'+i}));
  const adj = nodes.map((_, i) => [i ^ 1]);
  loadLayout()(nodes, nodes.map((_, i) => i), adj, new Map(), 1);
  const center = [0,1,2].map(k => nodes.reduce((sum,n) => sum+n.to[k],0)/nodes.length);
  const radii = nodes.map(n => Math.hypot(...n.to.map((x,k) => x-center[k])));
  const radius = Math.max(...radii);
  assert(Number.isFinite(radius) && radius > 0);
  assert(radii.filter(r => r < radius/2).length >= 15);
  assert(radii.filter(r => r < radius/3).length >= 5);
});

test('a hub has stable neighbors throughout its volume', () => {
  const layout = loadLayout();
  for (const count of [30, 100, 200]) {
    const nodes = Array.from({length:count+1}, (_, i) => ({id:'test'+i}));
    const pairs = [], adj = nodes.map(() => []), memo = new Map();
    for (let i=1; i<=count; i++) {
      adj[0].push(i); adj[i].push(0); pairs.push(0,i);
    }
    layout(nodes, pairs, adj, memo, 1);
    const coords = nodes.map(n => [...n.to]);
    const radii = coords.slice(1).map(p => Math.hypot(...p.map((x,k) => x-coords[0][k]))).sort((a,b) => a-b);
    assert(radii[Math.floor(count * 0.1)] < radii.at(-1) * 0.65, 'missing inner neighbors');
    assert(radii[Math.floor(count * 0.8)] > radii.at(-1) * 0.8, 'missing outer neighbors');
    assert(coords.some(p => p[2] > coords[0][2]) && coords.some(p => p[2] < coords[0][2]));
    layout(nodes, pairs, adj, memo, 1.6);
    assert.deepEqual(nodes.map(n => [...n.to]), coords);
  }
});
