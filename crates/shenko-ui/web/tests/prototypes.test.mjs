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
      import { Button, Toggle, DisclosureRoot, DisclosureTrigger, DisclosureContent, MessageBubble,
        CardRoot, CardHeader, CardContent, ToggleGroupRoot, ToggleGroupItem, ProtoInput, ProtoTextarea } from './src/ui-kit.tsx';
      export const html = (...args) => renderToStaticMarkup(h(...args));
      export { h, Button, Toggle, DisclosureRoot, DisclosureTrigger, DisclosureContent, MessageBubble,
        CardRoot, CardHeader, CardContent, ToggleGroupRoot, ToggleGroupItem, ProtoInput, ProtoTextarea };`,
    resolveDir: webRoot, sourcefile: 'prototypes-consumer.tsx', loader: 'tsx',
  },
  bundle: true, write: false, format: 'cjs', platform: 'node', jsx: 'automatic', tsconfig: `${webRoot}/tsconfig.json`,
  alias: { react: `${webRoot}/node_modules/react`, 'react-dom': `${webRoot}/node_modules/react-dom` },
  define: { 'process.env.NODE_ENV': '"production"' },
});
const module = { exports: {} };
new Function('module', 'exports', 'require', output.outputFiles[0].text)(module, module.exports, process.getBuiltinModule('node:module').createRequire(import.meta.url));
const { html, h, Button, Toggle, DisclosureRoot, DisclosureTrigger, DisclosureContent, MessageBubble,
  CardRoot, CardHeader, CardContent, ToggleGroupRoot, ToggleGroupItem, ProtoInput, ProtoTextarea } = module.exports;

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

test('compiled upstream Card and ToggleGroup keep their classes and semantics', () => {
  const card = html(CardRoot, { styleProfile: 'rhea', size: 'sm', className: 'widget-tile' },
    h(CardHeader, { styleProfile: 'rhea', className: 'widget-head' }, 'head'),
    h(CardContent, { styleProfile: 'rhea', className: 'widget-body' }, 'body'));
  assert.match(card, /class="[^"]*\bbg-card\b[^"]*\bwidget-tile\b/);
  assert.match(card, /class="[^"]*\bwidget-head\b/);
  assert.match(card, /class="[^"]*\bwidget-body\b/);
  const group = html(ToggleGroupRoot, { styleProfile: 'rhea', value: ['im'], className: 'tab-switch', a11yLabel: 'Views' },
    h(ToggleGroupItem, { styleProfile: 'rhea', value: 'im', className: 'tab-item' }, 'Chat'));
  assert.match(group, /role="group"/);
  assert.match(group, /aria-label="Views"/);
  assert.match(group, /class="[^"]*\btab-switch\b/);
  assert.match(group, /class="[^"]*\btab-item\b/);
});

test('compiled upstream Input and Textarea keep their native roles and styles', () => {
  const input = html(ProtoInput, {
    styleProfile: 'rhea', className: 'input is-mono', value: 'draft', placeholder: 'new',
    ariaLabel: 'Config value', labelledBy: 'config-label'
  });
  assert.match(input, /<input\b/);
  assert.match(input, /role="textbox"/);
  assert.match(input, /aria-label="Config value"/);
  assert.match(input, /class="[^"]*\binput\b[^"]*\bis-mono\b/);
  const textarea = html(ProtoTextarea, {
    styleProfile: 'rhea', className: 'composer-input', value: 'message', rows: 2,
    ariaLabel: 'Message'
  });
  assert.match(textarea, /<textarea\b/);
  assert.match(textarea, /role="textbox"/);
  assert.match(textarea, /aria-label="Message"/);
  assert.match(textarea, /class="[^"]*\bcomposer-input\b/);
});
