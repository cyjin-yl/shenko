/**
 * Naming and claiming are reachable from the interface (issue #247).
 *
 * `owner.rs` has always exposed the claim, but a reader could not see who owns
 * an installation or hand over the credential from the page. The context panel
 * renders that state, and the credential field only ever emits the owner
 * actions: it is never part of the conversation the subject reads.
 *
 * The section itself stays internal to `surfaces.tsx`, so the bundle below
 * exports it at load time instead of widening the module for a test.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { build } from 'esbuild';
import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';

const webRoot = fileURLToPath(new URL('../', import.meta.url));
const cacheRoot = join(webRoot, 'node_modules', '.cache');
mkdirSync(cacheRoot, { recursive: true });
const bundlePath = join(mkdtempSync(join(cacheRoot, 'shenko-ownership-')), 'consumer.mjs');
await build({
  stdin: {
    contents: "export { ContextPanel, OwnershipSection } from '../src/surfaces.tsx'; export { text } from '../src/messages.ts';",
    resolveDir: join(webRoot, 'tests'),
    sourcefile: 'ownership-consumer.mjs',
  },
  bundle: true,
  outfile: bundlePath,
  format: 'esm',
  platform: 'node',
  jsx: 'automatic',
  external: ['react', 'react-dom', 'react/jsx-runtime'],
  plugins: [{
    name: 'export-ownership-section',
    setup(plugin) {
      plugin.onLoad({ filter: /surfaces\.tsx$/ }, (args) => ({
        contents: `${readFileSync(args.path, 'utf8')}\nexport { OwnershipSection };\n`,
        loader: 'tsx',
        resolveDir: dirname(args.path),
      }));
    },
  }],
});
/**
 * The panel's graph reads the page while it loads, so the bundle is imported
 * into a quiet one: no URL to read and no viewport to measure. Without this
 * the import dies on `location` before any of the panel can be rendered.
 */
const quietPage = {
  location: { search: '', href: 'http://localhost/', origin: 'http://localhost' },
  matchMedia: () => ({ matches: false, addEventListener() {}, removeEventListener() {} }),
};
for (const [name, value] of Object.entries(quietPage)) {
  Object.defineProperty(globalThis, name, { value, configurable: true, writable: true });
}
const { ContextPanel, OwnershipSection, text } = await import(pathToFileURL(bundlePath).href);

const node = (owner_state) => ({
  node_id: 'context',
  kind: 'context',
  props: {
    owner_state,
    claim_draft: '',
    owner_claim_ref: 'owner.claim',
    owner_claim_draft_ref: 'owner.claim_draft',
  },
});

/** Finds the first element in a rendered tree whose props satisfy `match`. */
function find(element, match) {
  if (Array.isArray(element)) return element.map((child) => find(child, match)).find(Boolean);
  if (!element || typeof element !== 'object' || !element.props) return undefined;
  if (match(element)) return element;
  return find(element.props.children, match);
}

test('an unclaimed installation offers a claim credential that emits only owner actions', () => {
  const emitted = [];
  const emit = (...args) => emitted.push(args);
  const tree = OwnershipSection({ node: node({ available: true, claimed: false }), emit });
  const markup = renderToStaticMarkup(tree);

  assert.match(markup, /aria-labelledby="owner-section-label"/);
  assert.ok(markup.includes(text('owner.section')), 'the section does not say what it is about');
  assert.ok(markup.includes(text('owner.unclaimed')), 'an unclaimed installation is not reported as unclaimed');
  assert.ok(markup.includes(text('owner.claim')), 'there is no claim control');
  assert.ok(markup.includes(text('owner.claimHint')), 'the credential is not explained');

  // The proto-ui control applies its native attributes when it attaches in the
  // browser, so the served markup alone cannot show the name it ends up with.
  // What the surface is responsible for is what it hands the control, and that
  // the label it points at is really in the document.
  const field = find(tree, (element) => typeof element.props.onValueChange === 'function');
  assert.ok(field, 'the credential field cannot be typed into');
  assert.equal(field.props.labelledBy, 'owner-section-label');
  assert.ok(markup.includes('id="owner-section-label"'), 'the label the field points at is not in the document');
  assert.equal(field.props.placeholder, text('owner.credential'));
  assert.equal(field.props.value, '', 'the field does not show the draft the backend holds');
  field.props.onValueChange({ value: 'issued-credential' });
  assert.deepEqual(emitted.at(-1), ['context', 'owner.claim_draft', { value: 'issued-credential' }]);

  const claim = find(tree, (element) => typeof element.props.onClick === 'function' && element.props.children === text('owner.claim'));
  assert.ok(claim, 'the claim control has no action');
  claim.props.onClick();
  assert.deepEqual(emitted.at(-1), ['context', 'owner.claim']);
  assert.deepEqual(emitted.map(([, action]) => action), ['owner.claim_draft', 'owner.claim']);
});

test('a claimed installation shows its state and takes no credential', () => {
  const claimed = OwnershipSection({ node: node({ available: true, claimed: true }), emit() {} });
  const markup = renderToStaticMarkup(claimed);
  assert.ok(markup.includes(text('owner.claimed')));
  assert.ok(!markup.includes(text('owner.claimHint')));
  assert.equal(find(claimed, (element) => typeof element.props.onValueChange === 'function'), undefined,
    'a claimed installation must not ask for a credential again');
  assert.equal(find(claimed, (element) => typeof element.props.onClick === 'function'), undefined,
    'a claimed installation must not offer to claim again');

  const pending = renderToStaticMarkup(OwnershipSection({ node: node({ available: true, claim_pending: true }), emit() {} }));
  assert.ok(pending.includes(text('owner.pending')), 'a pending claim is not reported as pending');

  const unavailable = renderToStaticMarkup(OwnershipSection({ node: node({ available: false }), emit() {} }));
  assert.ok(unavailable.includes(text('owner.unavailable')));
});

test('the subject card reaches naming and claiming', () => {
  const panel = {
    node_id: 'context',
    kind: 'context',
    props: {
      open: true,
      sections: [],
      owner_state: { available: true, claimed: false },
      claim_draft: '',
      owner_claim_ref: 'owner.claim',
      owner_claim_draft_ref: 'owner.claim_draft',
    },
  };
  const projection = {
    connection: 'online',
    source: 'live',
    identity: { display_name: 'Shenko', naming: 'self_chosen', revision: 3 },
  };
  const markup = renderToStaticMarkup(createElement(ContextPanel, {
    node: panel, projection, emit() {}, onMessage() {},
  }));

  assert.ok(markup.includes(text('identity.naming.self_chosen')), 'the card does not say where the name came from');
  assert.ok(markup.includes(text('subject.message')), 'the card offers no way to talk to the subject');
  assert.match(markup, /aria-labelledby="owner-section-label"/, 'the ownership section is not reachable from the card');
  assert.ok(markup.includes(text('owner.claim')), 'the card offers no way to hand over the claim credential');
  assert.ok(markup.includes(text('owner.claimHint')), 'the card does not explain the credential it asks for');
});
