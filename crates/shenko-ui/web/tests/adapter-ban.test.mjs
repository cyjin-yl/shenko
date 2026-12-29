// Issues #711 / #294: no Proto-UI family may fall back to the runtime adapter.
//
// `pnpm run build` already refuses to publish such a graph, but it runs after
// `pnpm run test`. These cases bundle the same real browser entry with the same
// esbuild settings, so a regression fails the unit suite first. They are also
// deliberately stricter than the publisher: an adapter or runtime package
// counts as a violation at any depth, including its published `dist`.
import assert from 'node:assert/strict';
import { existsSync, readFileSync, readdirSync, realpathSync } from 'node:fs';
import { dirname, join, relative, resolve, sep } from 'node:path';
import { fileURLToPath } from 'node:url';
import test from 'node:test';

const webRoot = fileURLToPath(new URL('../', import.meta.url));
const pin = JSON.parse(readFileSync(join(webRoot, 'upstream-pin.json'), 'utf8'));

// `pnpm run check` links the pinned packages into web/node_modules; recover the
// reviewed checkout from that link when PROTO_UI_SOURCE is not exported.
function sourceRoot() {
  const configured = process.env.PROTO_UI_SOURCE;
  if (configured && existsSync(configured)) return realpathSync(configured);
  const scope = join(webRoot, 'node_modules', '@proto.ui');
  if (!existsSync(scope)) {
    throw new Error('Run `pnpm run check` first: the pinned Proto-UI packages are not linked');
  }
  return dirname(dirname(realpathSync(scope)));
}

function resolveStaticManifest(webRoot) {
  const direct = resolve(webRoot, "..", "src", "static", "build-manifest.json");
  if (existsSync(direct)) return direct;
  const fromCi = resolve(webRoot, "..", "..", "committed", "build-manifest.json");
  if (existsSync(fromCi)) return fromCi;
  return resolve(webRoot, "..", "..", "..", "..", "crates", "shenko-ui", "src", "static", "build-manifest.json");
}
const root = sourceRoot();
const { build } = await import('esbuild');
const bundle = await build({
  absWorkingDir: webRoot,
  entryPoints: { app: join(webRoot, 'src', 'main.tsx') },
  // Nothing is written; the cases only read the resolved module graph.
  outdir: join(webRoot, 'generated', 'adapter-ban'),
  chunkNames: 'chunks/[name]-[hash]',
  splitting: true,
  metafile: true,
  bundle: true,
  minify: true,
  write: false,
  format: 'esm',
  platform: 'browser',
  target: ['es2022'],
  jsx: 'automatic',
  legalComments: 'eof',
  sourcemap: false,
  tsconfig: join(webRoot, 'tsconfig.json'),
  nodePaths: [join(root, 'node_modules')],
  alias: {
    react: join(webRoot, 'node_modules', 'react'),
    'react-dom': join(webRoot, 'node_modules', 'react-dom'),
  },
  define: { 'process.env.NODE_ENV': '"production"' },
  logLevel: 'warning',
});

const inputs = bundle.metafile.inputs;
const upstreamPath = (file) => relative(root, resolve(webRoot, file)).split(sep).join('/');
const isUpstream = (file) => !upstreamPath(file).startsWith('..');

test('the browser graph carries no Proto-UI runtime adapter, runtime package or legacy prototype entry', () => {
  const violations = [];
  for (const file of Object.keys(inputs)) {
    const path = upstreamPath(file);
    if (isUpstream(file)) {
      if (/^packages\/(?:adapters|runtime)\//.test(path)) violations.push(`${file} -> ${path}`);
      if (/^packages\/prototypes\/(?:base|shadcn)\/dist\//.test(path)) violations.push(`${file} -> ${path}`);
      // Compiled Prototypes may import the compiler's published support source
      // and the public packages' own dist, but never an upstream source file
      // that bypasses the pinned public package exports.
      if (/^packages\/(?:[^/]+\/)+src\//.test(path) && !path.startsWith('packages/compiler/src/support/')) {
        violations.push(`${file} -> ${path}`);
      }
    }
    if (/(?:^|\/)node_modules\/@proto\.ui\/(?:adapter-[^/]+|runtime)\//.test(file)) violations.push(file);
  }
  assert.deepEqual(violations, []);
});

test('every pinned Prototype reaches the browser only as compiled React source', () => {
  const components = [
    ...pin.own_prototypes.map(name => name.split('-').map(part => part[0].toUpperCase() + part.slice(1)).join('')),
    ...pin.upstream_prototypes.map(({ component }) => component),
  ];
  const missing = [];
  const interpreted = [];
  for (const component of components) {
    const input = inputs[`generated/prototypes/${component}.ts`];
    if (!input) {
      missing.push(component);
      continue;
    }
    if (input.imports.some(dep => /^@proto\.ui\/(?:core|hooks)$/.test(dep.original))) interpreted.push(component);
  }
  // Authoring sources are compiler inputs only; the browser never imports them.
  const authoring = Object.keys(inputs).filter(file => /^prototypes\//.test(file));
  assert.deepEqual(missing, []);
  assert.deepEqual(interpreted, []);
  assert.deepEqual(authoring, []);
  assert.equal(components.length, pin.own_prototypes.length + pin.upstream_prototypes.length);
});

test('the pin and the shipped static manifest both declare a fully compiled realisation', () => {
  assert.deepEqual(pin.adopted_families, []);
  assert.deepEqual(pin.adapted_variants, {});
  assert.equal(pin.compiler.status, 'compiled');
  // scripts/ci/web_assets.py requires exactly these three reviewed public
  // entries, so the pin keeps adapter-react even though no family uses it.
  assert.deepEqual(
    pin.packages.map(entry => entry.slice(0, entry.lastIndexOf('@'))).sort(),
    ['@proto.ui/adapter-react', '@proto.ui/cli', '@proto.ui/prototypes-shadcn'],
  );
  const manifest = JSON.parse(
    readFileSync(resolveStaticManifest(webRoot), 'utf8'),
  );
  assert.deepEqual(manifest.adopted_families, []);
  assert.deepEqual(manifest.realisation.adapter, []);
  assert.deepEqual(manifest.realisation.adapted_variants, []);
  assert.equal(manifest.adoption.runtime, null);
  assert.deepEqual(manifest.adoption.compiled_runtime_inputs, []);
  assert.equal(manifest.compiler.runtime_imported, false);
  assert.equal(manifest.compiler.status, 'compiled');
});

test('web sources import only the reviewed Proto-UI authoring and prototype entry points', () => {
  const allowed = /^@proto\.ui\/(?:core\/authoring|authoring|prototypes-base\/|prototypes-shadcn\/)/;
  const violations = [];
  const walk = (directory) => {
    for (const entry of readdirSync(directory, { withFileTypes: true })) {
      const path = join(directory, entry.name);
      if (entry.isDirectory()) {
        walk(path);
      } else if (/\.(?:ts|tsx)$/.test(entry.name)) {
        const text = readFileSync(path, 'utf8');
        if (/createReactAdapter/.test(text)) violations.push(`${relative(webRoot, path)}: createReactAdapter`);
        for (const [, specifier] of text.matchAll(/['"](@proto\.ui\/[^'"]+)['"]/g)) {
          if (!allowed.test(specifier)) violations.push(`${relative(webRoot, path)}: ${specifier}`);
        }
      }
    }
  };
  walk(join(webRoot, 'src'));
  walk(join(webRoot, 'prototypes'));
  assert.deepEqual(violations, []);
});
