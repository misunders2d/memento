// Optional browser regression test. All network replies are synthetic, including on failure.
const assert = require('node:assert/strict');
const path = require('node:path');
const test = require('node:test');
const {chromium} = require('playwright-core');
const explorerSource = require('node:fs').readFileSync(path.join(__dirname, '../src/memento/ui/explore.js'), 'utf8');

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
