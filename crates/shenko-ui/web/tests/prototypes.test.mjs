/** Shenko's own controls are compiled from prototypes/*.proto.ts (decision 0010). */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { fileURLToPath } from 'node:url';
import { build } from 'esbuild';

const webRoot = fileURLToPath(new URL('../', import.meta.url));
const output = await build({
  stdin: {
    contents: `import { createElement as h } from 'react';
      import { renderToStaticMarkup } from 'react-dom/server';
      import { Button, Toggle, DisclosureRoot, DisclosureTrigger, DisclosureContent, MessageBubble } from './src/ui-kit.tsx';
      export const html = (...args) => renderToStaticMarkup(h(...args));
      export { h, Button, Toggle, DisclosureRoot, DisclosureTrigger, DisclosureContent, MessageBubble };`,
    resolveDir: webRoot, sourcefile: 'prototypes-consumer.tsx', loader: 'tsx',
  },
  bundle: true, write: false, format: 'cjs', platform: 'node', jsx: 'automatic', tsconfig: `${webRoot}/tsconfig.json`,
  alias: { react: `${webRoot}/node_modules/react`, 'react-dom': `${webRoot}/node_modules/react-dom` },
  define: { 'process.env.NODE_ENV': '"production"' },
});
const module = { exports: {} };
new Function('module', 'exports', 'require', output.outputFiles[0].text)(module, module.exports, process.getBuiltinModule('node:module').createRequire(import.meta.url));
const { html, h, Button, Toggle, DisclosureRoot, DisclosureTrigger, DisclosureContent, MessageBubble } = module.exports;

test('the controls render their roles, states and Shenko styles', () => {
  const send = html(Button, { size: 'icon', place: 'send', label: 'Send', disabled: true }, 'x');
  for (const part of ['role="button"', 'aria-disabled="true"', 'tabindex="-1"', 'sk-button-icon', ' send"', '>Send</span>']) assert.ok(send.includes(part), part);
  assert.match(html(Toggle, { active: true, label: 'Wrap', onChange() {} }, 'x'), /sk-toggle is-active/);
  assert.match(html(MessageBubble, { side: 'self', tail: true, tone: 'pending' }, 'hi'), /class="shenko-bubble shenko-bubble-self shenko-bubble-tail shenko-bubble-pending"[^>]*>hi</);
});

test('a disclosure keeps its body off the page until it is open', () => {
  const row = (open) => html(DisclosureRoot, { open }, h(DisclosureTrigger, null, 'line'), h(DisclosureContent, null, 'body'));
  assert.match(row(false), /aria-expanded="false"/);
  assert.ok(!row(false).includes('body<'));
});
