// Optional browser regression test. All network replies are synthetic, including on failure.
const assert = require('node:assert/strict');
const path = require('node:path');
const test = require('node:test');
const {chromium} = require('playwright-core');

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
  await page.click('#panel-close');
  await page.click('#back');
  await page.setViewportSize({width: 320, height: 720});
  await page.click('[data-mode=list]');
  await visible('.memories li');
  assert(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  assert.deepEqual(errors, []);
});
