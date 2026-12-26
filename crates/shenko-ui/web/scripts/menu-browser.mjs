// 使用真实 Playground 演示数据。可用 PUI_MENU_ASSETS 指定对照构建的静态目录。
import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { mkdir, readFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { createRequire } from 'node:module';

const root = fileURLToPath(new URL('../../src/', import.meta.url));
const assets = path.resolve(process.env.PUI_MENU_ASSETS ?? path.join(root, 'static'));
const evidence = process.env.PUI_EVIDENCE_DIR ?? 'generated/menu';
await mkdir(evidence, { recursive: true });
const server = createServer(async (request, response) => {
  try {
    const { pathname } = new URL(request.url, 'http://127.0.0.1');
    const file = pathname === '/' ? path.join(root, 'index.html') : path.resolve(assets, pathname.slice(8));
    if (pathname !== '/' && (!pathname.startsWith('/assets/') || !file.startsWith(assets + path.sep))) {
      response.writeHead(404).end(); return;
    }
    const mime = { '.html': 'text/html', '.js': 'text/javascript', '.css': 'text/css', '.json': 'application/json' };
    const bytes = await readFile(file);
    response.writeHead(200, { 'Content-Type': mime[path.extname(file)] ?? 'application/octet-stream' }).end(bytes);
  } catch { response.writeHead(404).end(); }
});
const { chromium } = process.env.PUI_PLAYWRIGHT_MODULE
  ? await import(pathToFileURL(process.env.PUI_PLAYWRIGHT_MODULE).href)
  : createRequire(path.join(process.env.PROTO_UI_SOURCE, 'apps/www/package.json'))('playwright-core');
const browser = await chromium.launch({ executablePath: process.env.PUI_CHROME_EXECUTABLE, chromiumSandbox: true });
try {
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  const page = await browser.newPage({ viewport: { width: 1440, height: 920 }, locale: 'en-US', hasTouch: true });
  const errors = [];
  page.on('pageerror', error => { errors.push(error.message); console.error(error); });
  page.setDefaultTimeout(3500);
  await page.clock.setFixedTime(new Date('2026-12-26T10:00:00Z'));
  await page.goto(`http://127.0.0.1:${server.address().port}/?demo=1&theme=light`, { waitUntil: 'networkidle' });
  await page.keyboard.press('Control+3');
  const slot = page.locator('.widget-slot:visible').first();
  const trigger = slot.locator('.widget-menu-trigger');
  const context = slot.locator('.widget-cm-trigger');
  const menu = page.locator('.widget-menu-content:visible');
  const items = menu.getByRole('menuitem');
  const key = key => page.keyboard.press(key);
  const focus = async locator => {
    await locator.waitFor({ state: 'visible' });
    assert.equal(await locator.evaluate(e => e === document.activeElement), true,
      await page.evaluate(() => document.activeElement.outerHTML.slice(0, 270)));
  };
  async function snapshot(name) {
    await menu.waitFor();
    await page.mouse.move(300, 420);
    await page.waitForTimeout(300);
    console.log(name, await menu.boundingBox());
    await page.screenshot({ path: path.join(evidence, name + '.png'), animations: 'disabled' });
  }
  await slot.hover();
  await trigger.click();
  await snapshot('dropdown');
  await focus(items.first());
  assert.equal(await trigger.getAttribute('aria-controls'), await menu.getAttribute('id'));
  assert.equal(await trigger.getAttribute('aria-expanded'), 'true');
  await key('ArrowDown'); await focus(items.nth(1));
  await key('Home'); await focus(items.first());
  await key('s'); await focus(items.nth(2));
  await key('q'); await focus(items.nth(3));
  await key('w'); await focus(items.nth(5));
  await key('Escape'); await menu.waitFor({ state: 'hidden' }); await focus(trigger);
  await key('ArrowUp'); await menu.waitFor(); await focus(items.last());
  await key('Escape'); await menu.waitFor({ state: 'hidden' });
  const box = await context.boundingBox();
  const x = Math.floor(box.x + 20), y = Math.floor(box.y + 16);
  await page.mouse.click(x, y, { button: 'right' });
  await snapshot('context');
  await focus(items.first());
  const bounds = await menu.boundingBox();
  assert.ok(Math.abs(bounds.x - x) < 1 && Math.abs(bounds.y - y) < 1);
  await key('End'); await focus(items.last());
  await key('Escape'); await menu.waitFor({ state: 'hidden' }); await focus(context);
  await key('Shift+F10'); await menu.waitFor(); await focus(items.first());
  await page.mouse.click(300, 420); await menu.waitFor({ state: 'hidden' });
  await slot.hover(); await trigger.click(); await menu.waitFor();
  await key('s'); await focus(items.nth(2));
  await page.waitForTimeout(450);
  await key('q'); await focus(items.nth(2));
  await key('s'); await focus(items.nth(3));
  await key('Enter'); await menu.waitFor({ state: 'hidden' });
  assert.equal(await slot.getAttribute('data-cols'), '2');
  assert.equal(await slot.getAttribute('data-rows'), '2');
  await focus(trigger);
  await key('Enter'); await menu.waitFor(); await focus(items.first());
  await key('Tab'); await menu.waitFor({ state: 'hidden' });

  const touch = await page.context().newCDPSession(page);
  try {
    const point = { id: 7, x, y, radiusX: 1, radiusY: 1, force: 1 };
    await touch.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [point] });
    await menu.waitFor();
    await touch.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
    await snapshot('hold');
    assert.equal(await context.getAttribute('aria-controls'), await menu.getAttribute('id'));
    await key('Escape'); await menu.waitFor({ state: 'hidden' });

    await slot.hover();
    const more = await trigger.boundingBox();
    const finger = { ...point, x: Math.floor(more.x + more.width / 2), y: Math.floor(more.y + more.height / 2) };
    await slot.evaluate(el => {
      window.menuOpens = [];
      for (const name of ['widget-cm-trigger', 'widget-menu-trigger']) {
        const button = el.querySelector('.' + name);
        new MutationObserver(records => {
          for (const record of records) if (record.oldValue !== 'true' && button.getAttribute('aria-expanded') === 'true') window.menuOpens.push(name);
        }).observe(button, { attributeFilter: ['aria-expanded'], attributeOldValue: true });
      }
    });
    const press = () => touch.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [finger] });
    const release = () => touch.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
    await press();
    await page.waitForTimeout(650);
    assert.equal(await context.getAttribute('aria-expanded'), 'true');
    await release();
    await page.waitForTimeout(150);
    const opens = await page.evaluate(() => window.menuOpens);
    console.log('长按更多后松手', opens, await menu.count());
    assert.deepEqual(opens, ['widget-cm-trigger']);
    assert.equal(await menu.count(), 1);
    assert.equal(await context.getAttribute('aria-controls'), await menu.getAttribute('id'));
    await key('Escape'); await menu.waitFor({ state: 'hidden' });
    await slot.hover(); await press(); await release();
    await menu.waitFor();
    assert.equal(await trigger.getAttribute('aria-controls'), await menu.getAttribute('id'));
    assert.deepEqual(await page.evaluate(() => window.menuOpens), ['widget-cm-trigger', 'widget-menu-trigger']);
    await key('Escape'); await menu.waitFor({ state: 'hidden' });
  } finally { await touch.detach(); }

  const edge = await page.locator('.widget-head-bar:visible').evaluateAll(nodes => {
    const rect = nodes.map(node => node.getBoundingClientRect())
      .find(r => r.right > innerWidth - 100 && r.top > 0 && r.bottom < innerHeight);
    return rect && { x: Math.floor(rect.right - 10), y: Math.floor(rect.top + 12) };
  });
  assert.ok(edge);
  await page.mouse.click(edge.x, edge.y, { button: 'right' });
  await snapshot('edge');
  const clamped = await menu.boundingBox();
  assert.ok(Math.abs(clamped.x + clamped.width - edge.x) < 1 && clamped.x >= 0);
  await key('Escape'); await menu.waitFor({ state: 'hidden' });
  // 同一张卡片的底边已在屏幕外。禁止 focus 自动滚动掩盖键盘锚点越界。
  await page.setViewportSize({ width: 1440, height: 320 });
  await context.evaluate(el => el.focus({ preventScroll: true }));
  const card = await context.boundingBox();
  assert.ok(card.y < 320 && card.y + card.height > 320, JSON.stringify(card));
  await key('Shift+F10'); await menu.waitFor(); await focus(items.first());
  await key('End'); await focus(items.last());
  await page.waitForTimeout(300);
  const last = await items.last().boundingBox();
  assert.ok(last.y >= 0 && last.y + last.height <= 320, JSON.stringify(last));
  console.log('键盘菜单末项', last);
  await key('Escape'); await menu.waitFor({ state: 'hidden' }); await focus(context);
  const zh = await browser.newPage({ viewport: { width: 1440, height: 920 }, locale: 'zh-CN' });
  zh.on('pageerror', error => errors.push(error.message));
  await zh.goto(page.url(), { waitUntil: 'networkidle' });
  await zh.keyboard.press('Control+3');
  const firstCard = zh.locator('.widget-slot:visible').first();
  await firstCard.hover();
  await firstCard.locator('.widget-menu-trigger').click();
  const selected = zh.locator('[role="menuitem"]:focus');
  await selected.waitFor();
  await zh.keyboard.type('fang');
  assert.match(await selected.innerText(), /方卡/);
  await zh.keyboard.press('Escape');
  await zh.locator('.widget-menu-content:visible').waitFor({ state: 'hidden' });
  await zh.keyboard.press('Enter');
  await selected.waitFor();
  await selected.evaluate(el => el.dispatchEvent(new KeyboardEvent('keydown', { key: '宽', bubbles: true })));
  assert.match(await selected.innerText(), /宽卡/);
  await zh.close();
  assert.deepEqual(errors, []);
  console.log('菜单交互通过', browser.version());
} finally {
  await browser.close();
  server.close();
}
