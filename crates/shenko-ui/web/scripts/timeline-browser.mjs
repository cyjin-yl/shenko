import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { createServer } from 'node:http';
import { mkdirSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, extname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const webRoot = dirname(dirname(fileURLToPath(import.meta.url)));
const upstream = process.env.PROTO_UI_SOURCE;
if (!upstream) throw new Error('PROTO_UI_SOURCE must name the pinned Proto-UI checkout');
const pin = JSON.parse(readFileSync(join(webRoot, 'upstream-pin.json'), 'utf8'));
const hash = (bytes) => createHash('sha256').update(bytes).digest('hex');
const generated = join(webRoot, 'generated');
mkdirSync(generated, { recursive: true });
const out = mkdtempSync(join(generated, 'timeline-browser-'));
const report = {
  scope: 'Real TimelineSurface in Chromium with controlled committed and streamed props; no model, AT or long-run claim.',
  upstreamCommit: pin.commit,
  command: [process.execPath, ...process.argv].join(' '),
  browserVersion: null,
  cases: [],
  observations: {},
  pageErrors: [],
  cleanupErrors: [],
  passed: false,
};

const linked = spawnSync(process.execPath, [join(webRoot, 'build.mjs'), '--link-only'], {
  cwd: webRoot,
  encoding: 'utf8',
  timeout: 120000,
});
if (linked.status !== 0) throw new Error(linked.stderr || linked.stdout || 'Proto-UI link failed');

const { build } = await import('esbuild');
await build({
  absWorkingDir: webRoot,
  entryPoints: [join(webRoot, 'tests', 'timeline-announcement.fixture.tsx')],
  outdir: out,
  entryNames: 'fixture',
  bundle: true,
  platform: 'browser',
  format: 'esm',
  target: ['es2022'],
  jsx: 'automatic',
  tsconfig: join(webRoot, 'tsconfig.json'),
  nodePaths: [join(upstream, 'node_modules')],
  alias: {
    react: join(webRoot, 'node_modules', 'react'),
    'react-dom': join(webRoot, 'node_modules', 'react-dom'),
  },
  define: { 'process.env.NODE_ENV': '"production"' },
  logLevel: 'silent',
});
const html = `<!doctype html><html lang="en"><head><meta charset="utf-8"><link rel="stylesheet" href="/fixture.css"></head><body><div id="root"></div><script type="module" src="/fixture.js"></script></body></html>`;
writeFileSync(join(out, 'index.html'), html);
const fixtureJs = join(out, 'fixture.js');
const fixtureCss = join(out, 'fixture.css');
const server = createServer((request, response) => {
  const pathname = decodeURIComponent(new URL(request.url, 'http://127.0.0.1').pathname);
  const file = pathname === '/' ? join(out, 'index.html')
    : pathname === '/fixture.js' ? fixtureJs
      : pathname === '/fixture.css' ? fixtureCss : null;
  if (!file) {
    response.writeHead(404).end();
    return;
  }
  const type = extname(file) === '.js' ? 'text/javascript' : extname(file) === '.css' ? 'text/css' : 'text/html';
  response.writeHead(200, { 'Content-Type': `${type}; charset=utf-8` });
  response.end(readFileSync(file));
});
await new Promise((done) => server.listen(0, '127.0.0.1', done));
const address = server.address();
if (!address || typeof address === 'string') throw new Error('fixture server did not bind a TCP port');
const base = `http://127.0.0.1:${address.port}/`;

const playwright = process.env.PUI_PLAYWRIGHT_MODULE
  ? await import(pathToFileURL(process.env.PUI_PLAYWRIGHT_MODULE).href)
  : createRequire(join(upstream, 'apps', 'www', 'package.json'))('playwright-core');
let browser;
let context;
try {
  browser = await playwright.chromium.launch({
    executablePath: process.env.PUI_CHROME_EXECUTABLE,
    headless: true,
    chromiumSandbox: process.env.PUI_CHROMIUM_SANDBOX !== '0',
  });
  report.browserVersion = browser.version();
  context = await browser.newContext({ viewport: { width: 1280, height: 900 }, locale: 'en-US', reducedMotion: 'reduce' });
  const page = await context.newPage();
  page.on('pageerror', (error) => report.pageErrors.push(String(error.stack ?? error)));
  await page.goto(base, { waitUntil: 'networkidle' });
  await page.waitForFunction(() => typeof window.renderTimeline === 'function');

  const part = (nodeId, step, content, committed, streaming = false) => ({
    node_id: nodeId,
    kind: 'subject_part',
    props: {
      part: {
        role: 'subject', content, message_id: `message-${nodeId}`, part_id: 'text/0',
        part_revision: '1', next_chunk_seq: 0, committed, step, step_id: `step-${nodeId}`,
        commit_ref: committed ? `commit-${nodeId}` : '', observed_at: '2026-12-08T00:00:00Z', gap: false,
        ...(streaming ? { stream_id: `stream-${nodeId}` } : {}),
      },
    },
    a11y: {}, layout: {}, action_refs: ['copy'], children: [],
  });
  const render = (entries) => page.evaluate((next) => window.renderTimeline(next), entries);
  const liveText = () => page.locator('.timeline > span[aria-live="polite"]').textContent();
  const waitAnnouncement = (step) => page.waitForFunction(
    (expected) => document.querySelector('.timeline > span[aria-live="polite"]')?.textContent === expected,
    `Committed content from round ${step}`,
  );

  const first = part('committed-1', 1, 'First committed answer. '.repeat(200), true);
  await render([first]);
  await waitAnnouncement(1);
  const firstText = await liveText();
  assert.ok(firstText.length <= 80, 'initial announcement is not bounded');
  assert.ok(!firstText.includes('First committed answer'), 'announcement repeats the answer body');
  report.cases.push({ name: 'committed content produces one bounded announcement', passed: true });

  await page.focus('#focus-anchor');
  const streamed = part('streamed-2', 2, 'STREAMED '.repeat(5000), false, true);
  await render([first, streamed]);
  await page.waitForTimeout(150);
  assert.equal(await liveText(), firstText, 'uncommitted streaming content changed the announcement');
  assert.equal(await page.evaluate(() => document.activeElement?.id), 'focus-anchor', 'streaming update stole focus');
  report.cases.push({ name: 'streamed tokens do not expand or replace the live announcement and do not steal focus', passed: true });

  const second = part('committed-2', 2, 'Second committed answer. '.repeat(200), true);
  await render([first, second]);
  await waitAnnouncement(2);
  const secondText = await liveText();
  assert.ok(secondText.length <= 80, 'second announcement is not bounded');
  assert.ok(!secondText.includes('Second committed answer'), 'second announcement repeats the answer body');
  assert.equal(await page.evaluate(() => document.activeElement?.id), 'focus-anchor', 'committed update stole focus');
  report.cases.push({ name: 'a new committed round updates the bounded announcement without stealing focus', passed: true });

  await page.evaluate(() => {
    window.__announcementMutations = 0;
    const live = document.querySelector('.timeline > span[aria-live="polite"]');
    new MutationObserver(() => { window.__announcementMutations += 1; })
      .observe(live, { childList: true, subtree: true, characterData: true });
  });
  const repeated = part('committed-2', 2, 'Changed body under the same committed identity. '.repeat(200), true);
  await render([first, repeated]);
  await page.waitForTimeout(200);
  const mutations = await page.evaluate(() => window.__announcementMutations);
  assert.equal(mutations, 0, 'repeated committed identity rewrote the live region');
  assert.equal(await liveText(), secondText, 'repeated committed identity changed the announcement');
  report.cases.push({ name: 'repeated committed identity is coalesced without another live-region mutation', passed: true });

  report.observations = {
    firstAnnouncement: firstText,
    secondAnnouncement: secondText,
    announcementLengths: [firstText.length, secondText.length],
    repeatedIdentityMutations: mutations,
    focusAfterUpdates: await page.evaluate(() => document.activeElement?.id),
    fixtureJsSha256: hash(readFileSync(fixtureJs)),
    fixtureCssSha256: hash(readFileSync(fixtureCss)),
    fixtureHtmlSha256: hash(readFileSync(join(out, 'index.html'))),
    observerSha256: hash(readFileSync(fileURLToPath(import.meta.url))),
  };
  // 把真实时间线放在有限高度内，阅读状态只由组件发出的事件驱动。
  await page.addStyleTag({ content: '.timeline { height: 480px }' });
  const surface = page.locator('.timeline-viewport');
  const reading = (state) => page.locator(`.timeline-capture[data-reading="${state}"]`).waitFor();
  const bottom = () => page.waitForFunction(() => {
    const el = document.querySelector('.timeline-viewport');
    return el.scrollTop > 0 && el.scrollHeight - el.clientHeight - el.scrollTop <= 1;
  });
  const sample = () => surface.evaluate((el) => {
    const top = el.getBoundingClientRect().top;
    const row = [...el.querySelectorAll('[data-entry-key]')].find(item => item.getBoundingClientRect().bottom > top + 8);
    return { key: row.dataset.entryKey, offset: row.getBoundingClientRect().top - top,
      top: el.scrollTop, extent: el.scrollHeight, height: el.clientHeight };
  });
  const messages = Array.from({ length: 20 }, (_, i) => part(`row-${i}`, i + 2, `第 ${i + 2} 轮。${'阅读中保持同一条消息和偏移。'.repeat(12)}`, true));
  await render(messages);
  await page.locator('[data-entry-key="row-19"]').waitFor();
  await bottom();
  await surface.hover();
  await page.mouse.wheel(0, -650);
  await reading('reading_history');
  const held = await sample();
  assert.ok(held.top + held.height < held.extent);
  assert.equal(await surface.evaluate(el => getComputedStyle(el).overflowAnchor), 'none');
  const stable = async (entries) => {
    const previous = await sample();
    await render(entries);
    await page.waitForFunction(extent => document.querySelector('.timeline-viewport').scrollHeight > extent, previous.extent);
    await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
    const current = await sample();
    assert.equal(current.key, held.key);
    assert.ok(Math.abs(current.offset - held.offset) <= 1, JSON.stringify({ held, current }));
    return current;
  };
  const stream = count => part('stream', 22, '持续输出。'.repeat(count), false, true);
  const appended = await stable([...messages, stream(100)]);
  const grown = await stable([...messages, stream(300)]);
  assert.equal(grown.top, held.top);
  const older = part('older', 1, '历史消息。'.repeat(120), true);
  const prepended = await stable([older, ...messages, stream(300)]);
  assert.ok(prepended.top > grown.top);
  report.observations.reading = { held, appended, grown, prepended };
  await surface.screenshot({ path: join(out, 'reading.png') });
  await page.mouse.wheel(0, prepended.extent);
  await reading('following_latest');
  await bottom();
  await render([older, ...messages, stream(500)]);
  await page.waitForFunction(extent => document.querySelector('.timeline-viewport').scrollHeight > extent, prepended.extent);
  await bottom();
  report.cases.push({ name: '滚轮离底后追加、流式增长与前插保留阅读锚点，回底恢复跟随', passed: true });

  await surface.focus();
  await page.keyboard.press('PageUp');
  await reading('reading_history');
  await page.keyboard.press('End');
  await bottom();
  await reading('following_latest');
  const thumb = page.locator('.timeline-thumb');
  const box = await thumb.boundingBox();
  assert.ok(box && box.height > 0 && box.height < held.height && box.width > 0);
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
  await page.mouse.down();
  await page.mouse.move(box.x + box.width / 2, box.y - 130, { steps: 8 });
  await page.mouse.up();
  await reading('reading_history');
  assert.ok((await thumb.boundingBox()).y < box.y - 100);
  const dragged = await sample();
  assert.ok(dragged.top + dragged.height < dragged.extent);
  await page.locator('.timeline-root').screenshot({ path: join(out, 'dragged.png') });
  await page.locator('.jump-latest [role="button"]').click();
  await bottom();
  await reading('following_latest');
  report.observations.dragged = dragged;
  report.cases.push({ name: '键盘翻页、End、滑块拖拽和回到最新', passed: true });
  // 通过浏览器发送原生触摸序列，避免合成 DOM 事件绕过滚动引擎。
  const cdp = await context.newCDPSession(page);
  await cdp.send('Emulation.setTouchEmulationEnabled', { enabled: true });
  const touch = (type, y) => cdp.send('Input.dispatchTouchEvent', {
    type, touchPoints: y === undefined ? [] : [{ x: 540, y }],
  });
  await touch('touchStart', 160);
  for (let y = 180; y <= 380; y += 20) await touch('touchMove', y);
  await touch('touchEnd');
  await reading('reading_history');
  await cdp.send('Emulation.setTouchEmulationEnabled', { enabled: false });
  await cdp.detach();
  await render([older, ...messages, stream(600)]);
  await page.waitForFunction(extent => document.querySelector('.timeline-viewport').scrollHeight > extent, dragged.extent);
  const touched = await sample();
  assert.ok(touched.top + touched.height < touched.extent);
  report.observations.touched = touched;
  report.cases.push({ name: '触摸翻阅历史后继续流入不抢回底部', passed: true });

  const both = page.locator('.sk-scroll-root.is-both');
  const horizontal = both.locator('.sk-scrollbar-x .sk-scroll-thumb');
  const vertical = both.locator('.sk-scrollbar-y .sk-scroll-thumb');
  const x = await horizontal.boundingBox();
  const y = await vertical.boundingBox();
  assert.ok(x && y && x.width > 90 && y.height > 40);
  await page.mouse.move(x.x + x.width / 2, x.y + x.height / 2);
  await page.mouse.down();
  await page.mouse.move(x.x + x.width / 2 + 100, x.y + x.height / 2, { steps: 5 });
  await page.mouse.up();
  const xy = both.locator('.sk-scroll-viewport');
  const offsets = await xy.evaluate(el => [el.scrollLeft, el.scrollTop]);
  assert.ok(offsets[0] > 200 && offsets[1] === 0);
  await xy.evaluate(el => { el.firstElementChild.style.width = '100%'; });
  await horizontal.waitFor({ state: 'hidden' });
  await vertical.waitFor({ state: 'visible' });
  // 两条轨道仍挂载，交角留白不变。只有内容高度变化才应改变纵向滑块长度。
  assert.equal((await vertical.boundingBox()).height, y.height);
  await xy.evaluate(el => { el.firstElementChild.style.height = '240px'; });
  await page.waitForFunction(height => document.querySelector('.sk-scrollbar-y .sk-scroll-thumb').getBoundingClientRect().height > height, y.height);
  report.observations.twoAxes = { x, y, offsets };
  report.cases.push({ name: '双轴横拖保持纵向位置，内容变窄收起横条，高度变化时重算滑块', passed: true });
  const handles = await page.evaluate(() => {
    const ref = window.readingRef;
    const exposed = ref.getExposes();
    const viewport = ref.getScrollElement();
    if (viewport !== ref.getViewport() || viewport !== exposed.getScrollElement() || viewport !== exposed.getViewport()) return [];
    exposed.pauseFollowing();
    ref.scrollTo({ top: 43 });
    const first = viewport.scrollTop;
    exposed.scrollBy(0, 17);
    const second = viewport.scrollTop;
    exposed.scrollTo(0, 82);
    ref.scrollBy({ top: -20 });
    const third = viewport.scrollTop;
    exposed.jumpToEnd();
    return [first, second, third, exposed.atEnd.get(), exposed.requestStatus.get()];
  });
  assert.deepEqual(handles, [43, 60, 62, true, 'applied']);
  report.cases.push({ name: '阅读视口 ref 和公开方法操作同一 DOM', passed: true });
  const frames = () => page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
  await frames();
  // 让旧位置的 scroll 先派发，再在同一个任务中写到底部并追加内容。
  await page.evaluate(() => {
    const ref = window.readingRef;
    ref.getExposes().pauseFollowing();
    ref.scrollTo(0, 50);
  });
  await frames();
  const automatic = await page.evaluate(async () => {
    const exposed = window.readingRef.getExposes();
    const view = exposed.getViewport();
    const states = [];
    const off = exposed.following.subscribe(event => states.push(event.next));
    exposed.jumpToEnd();
    const written = view.scrollTop;
    view.firstElementChild.style.height = '1250px';
    await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve())));
    off();
    return { states, written, top: view.scrollTop, atEnd: exposed.atEnd.get() };
  });
  report.observations.automatic = automatic;

  const anchor = { entry_key: 'row-13', entry_index: 13, offset: -30, scroll_top: 2200 };
  await page.evaluate(value => window.savePlace(value), anchor);
  await page.reload({ waitUntil: 'networkidle' });
  await page.addStyleTag({ content: '.timeline { height: 480px }' });
  await render(messages.slice(0, 14));
  await bottom(); await frames();
  const temporary = await sample();
  const persisted = await page.evaluate(() => window.readPlace());
  await render(messages);
  await page.locator('[data-entry-key="row-19"]').waitFor(); await frames();
  const restored = await sample();
  const savedAfterReplay = await page.evaluate(() => window.readPlace());
  const replayReading = await page.locator('.timeline-capture').getAttribute('data-reading');
  report.observations.reload = { temporary, persisted, restored, savedAfterReplay, replayReading };

  await surface.hover();
  await page.mouse.wheel(0, restored.extent);
  await bottom(); await frames();
  const initial = await thumb.boundingBox();
  const cx = initial.x + initial.width / 2;
  await page.mouse.move(cx, initial.y + initial.height / 2);
  await page.mouse.down();
  await page.mouse.move(cx, initial.y - 120, { steps: 4 });
  await reading('reading_history');
  const during = await sample();
  await render([older, ...messages, stream(1800)]);
  await page.waitForFunction(extent => document.querySelector('.timeline-viewport').scrollHeight > extent, during.extent);
  await page.mouse.move(cx, initial.y + initial.height, { steps: 6 });
  await page.mouse.up(); await frames();
  const end = await sample();
  const finalReading = await page.locator('.timeline-capture').getAttribute('data-reading');
  report.observations.growingDrag = { during, end, finalReading };

  assert.deepEqual(persisted, anchor);
  assert.deepEqual(savedAfterReplay, anchor);
  assert.equal(restored.key, anchor.entry_key);
  assert.ok(Math.abs(restored.offset - anchor.offset) <= 1);
  assert.equal(replayReading, 'reading_history');
  report.cases.push({ name: '刷新后部分回放暂时触底仍保留持久锚点，后续内容到齐恢复原偏移', passed: true });
  assert.deepEqual(automatic.states, ['following']);
  assert.ok(automatic.atEnd && automatic.top > automatic.written);
  report.cases.push({ name: '自动回底后立即增长，不因延迟的 scroll 暂停跟随', passed: true });
  assert.ok(end.extent > during.extent && end.extent - end.top - end.height <= 1);
  assert.equal(finalReading, 'following_latest');
  report.cases.push({ name: '按住滑块期间流式增长，拖到底到达新末尾并恢复跟随', passed: true });
  assert.deepEqual(report.pageErrors, []);
  report.passed = true;
} catch (error) {
  report.failure = String(error.stack ?? error);
  process.exitCode = 1;
} finally {
  if (context) await context.close().catch((error) => report.cleanupErrors.push(String(error)));
  if (browser) await browser.close().catch((error) => report.cleanupErrors.push(String(error)));
  await new Promise((done) => server.close(done));
  const output = process.env.SHENKO_UI_BROWSER_EVIDENCE ?? join(generated, 'timeline-browser-report.json');
  writeFileSync(output, `${JSON.stringify(report, null, 2)}\n`);
  console.log(JSON.stringify({ output, passed: report.passed, browserVersion: report.browserVersion, cases: report.cases.length, cleanupErrors: report.cleanupErrors.length }));
  if (report.cleanupErrors.length) process.exitCode = 1;
}
