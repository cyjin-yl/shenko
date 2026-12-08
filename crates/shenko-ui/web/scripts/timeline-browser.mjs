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
