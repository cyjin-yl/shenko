import { createHash } from 'node:crypto';
import { spawnSync } from 'node:child_process';
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  readdirSync,
  renameSync,
  rmSync,
  lstatSync,
  unlinkSync,
  statSync,
  symlinkSync,
  writeFileSync,
} from 'node:fs';
import { dirname, join, relative, resolve, sep } from 'node:path';
import { fileURLToPath } from 'node:url';

const webRoot = dirname(fileURLToPath(import.meta.url));
// Read the same pin as CI before loading build dependencies or changing any
// generated output. Independent source snapshots carry these original bytes.
let nodePinRoot = webRoot;
while (!existsSync(join(nodePinRoot, '.node-version'))) {
  const parent = dirname(nodePinRoot);
  if (parent === nodePinRoot) throw new Error('Missing .node-version for the Shenko UI build');
  nodePinRoot = parent;
}
const nodePinPath = join(nodePinRoot, '.node-version');
const requiredNode = readFileSync(nodePinPath, 'utf8').trim();
if (!/^\d+\.\d+\.\d+$/.test(requiredNode)) {
  throw new Error(`Expected an exact Node version in ${nodePinPath}`);
}
if (process.version !== `v${requiredNode}`) {
  throw new Error(`Node v${requiredNode} required by ${nodePinPath}; running ${process.version}`);
}
// `--link-only` links the pinned packages so `tsc` can resolve them, and stops.
const linkOnly = process.argv.includes('--link-only');
// A full generation must carry its upstream build evidence. Refuse a missing
// or incomplete receipt before replacing any chunks or static bytes.
let upstreamBuild = null;
if (!linkOnly) {
  const receiptPath = process.env.PROTO_UI_BUILD_RECEIPT;
  if (!receiptPath) {
    throw new Error('PROTO_UI_BUILD_RECEIPT must name the real public-closure build receipt before publishing static assets');
  }
  const receiptBytes = readFileSync(receiptPath);
  const receipt = JSON.parse(receiptBytes.toString('utf8'));
  if (!receipt.selectedCount || receipt.results?.length !== receipt.selectedCount) {
    throw new Error('Unexpected upstream build receipt shape');
  }
  upstreamBuild = {
    script: 'scripts/build/public-packages.mjs',
    selected_package_count: receipt.selectedCount,
    receipt_path: receiptPath,
    receipt_sha256: createHash('sha256').update(receiptBytes).digest('hex'),
  };
}
const { build } = await import('esbuild');

const crateRoot = resolve(webRoot, '..');
const staticDir = join(crateRoot, 'src', 'static');
const pin = JSON.parse(readFileSync(join(webRoot, 'upstream-pin.json'), 'utf8'));
const upstreamRoot = process.env.PROTO_UI_SOURCE;
if (!upstreamRoot || !existsSync(upstreamRoot)) {
  throw new Error('PROTO_UI_SOURCE must name the separately checked out pinned upstream source');
}
const sourceRoot = realpathSync(upstreamRoot);
const run = (command, args, options = {}) => {
  const result = spawnSync(command, args, { encoding: 'utf8', timeout: 120000, ...options });
  if (result.status !== 0) throw new Error(result.stderr || result.stdout || `${command} failed`);
  return (result.stdout ?? "").trim();
};
const actualCommit = run('git', ['-C', sourceRoot, 'rev-parse', 'HEAD']);
if (actualCommit !== pin.commit) throw new Error(`Proto-UI is ${actualCommit}, expected ${pin.commit}`);
const sha256 = (path) => createHash('sha256').update(readFileSync(path)).digest('hex');
const actualLock = sha256(join(sourceRoot, 'pnpm-lock.yaml'));
if (actualLock !== pin.lock_sha256) throw new Error('Proto-UI pnpm-lock.yaml does not match the reviewed pin');
const sourceAssets = [
  'packages/adapters/react/dist/index.js',
  ...pin.adopted_families.map((family) => `packages/prototypes/shadcn/dist/${family}/index.js`),
  'packages/cli/bin/proto-ui.js',
  'packages/cli/dist/services/proto-style-css.js',
  'packages/cli/src/generated/draft-family-style-tokens.ts',
  'packages/prototypes/liquid-glass/src/theme.ts',
];
for (const relative of sourceAssets) {
  if (!existsSync(join(sourceRoot, relative))) throw new Error(`Missing audited upstream artifact: ${relative}`);
}
for (const { source } of pin.upstream_prototypes) {
  if (!existsSync(join(sourceRoot, source))) throw new Error(`Missing compiled upstream source: ${source}`);
}

// Link actual package directories from the reviewed checkout. pnpm places
// workspace links in each package's own node_modules, not all at the root.
const protoScope = join(webRoot, 'node_modules', '@proto.ui');
if (existsSync(protoScope) && lstatSync(protoScope).isSymbolicLink()) {
  if (realpathSync(protoScope) !== realpathSync(join(sourceRoot, 'node_modules', '@proto.ui'))) {
    throw new Error('web/node_modules/@proto.ui is an unexpected symlink');
  }
  unlinkSync(protoScope);
}
if (existsSync(protoScope) && !lstatSync(protoScope).isDirectory()) {
  throw new Error('web/node_modules/@proto.ui is not a directory');
}
mkdirSync(protoScope, { recursive: true });
const packageDirectories = new Map();
for (const rootEntry of readdirSync(join(sourceRoot, 'packages'), { withFileTypes: true })) {
  if (!rootEntry.isDirectory()) continue;
  const direct = join(sourceRoot, 'packages', rootEntry.name);
  const candidates = [direct];
  for (const child of readdirSync(direct, { withFileTypes: true })) {
    if (child.isDirectory()) candidates.push(join(direct, child.name));
  }
  for (const candidate of candidates) {
    const manifestPath = join(candidate, 'package.json');
    if (!existsSync(manifestPath)) continue;
    const manifest = JSON.parse(readFileSync(manifestPath, 'utf8'));
    if (manifest.name?.startsWith('@proto.ui/')) packageDirectories.set(manifest.name, candidate);
  }
}
for (const [name, directory] of packageDirectories) {
  const link = join(protoScope, name.slice('@proto.ui/'.length));
  if (existsSync(link)) {
    if (realpathSync(link) !== realpathSync(directory)) throw new Error(`Unexpected package link: ${name}`);
  } else {
    symlinkSync(directory, link, 'dir');
  }
}

// The UI prints `pin.packages` verbatim in its build panel, so the pin must
// name versions the checked-out commit actually carries; a stale pin would
// make the interface claim a package revision that is not installed.
for (const entry of pin.packages) {
  const split = entry.lastIndexOf('@');
  const name = entry.slice(0, split);
  const version = entry.slice(split + 1);
  const directory = packageDirectories.get(name);
  if (!directory) throw new Error(`Pinned package ${name} is absent from the Proto-UI checkout`);
  const manifest = JSON.parse(readFileSync(join(directory, 'package.json'), 'utf8'));
  if (manifest.version !== version) {
    throw new Error(`${name} is ${manifest.version}, pinned as ${version}`);
  }
}

// Compile Shenko's own Prototypes to React source before anything reads them.
const compiledDir = join(webRoot, 'generated', 'prototypes');
rmSync(compiledDir, { recursive: true, force: true });
run(process.execPath, [join(sourceRoot, 'packages/app/src/cli-entry.mjs'), 'build', '--root', webRoot], { cwd: webRoot });

if (linkOnly) {
  console.log(`Linked Proto-UI ${pin.commit} packages and compiled ${pin.own_prototypes.length + pin.upstream_prototypes.length} Prototypes; skipped bundling`);
  process.exit(0);
}

const { appendCompiledStyles } = await import('./scripts/compiled-styles.mjs');
mkdirSync(staticDir, { recursive: true });
// Preserve prior generations outside the served tree. A new generation's
// manifest must name exactly its emitted modules, without stale demo chunks.
const chunkDir = join(staticDir, 'chunks');
if (existsSync(chunkDir)) {
  const generatedDir = join(webRoot, 'generated');
  mkdirSync(generatedDir, { recursive: true });
  const history = mkdtempSync(join(generatedDir, 'asset-history-'));
  renameSync(chunkDir, join(history, 'chunks'));
}
const bundle = await build({
  absWorkingDir: webRoot,
  entryPoints: { app: join(webRoot, 'src', 'main.tsx') },
  outdir: staticDir,
  chunkNames: 'chunks/[name]-[hash]',
  splitting: true,
  metafile: true,
  bundle: true,
  minify: true,
  format: 'esm',
  platform: 'browser',
  target: ['es2022'],
  jsx: 'automatic',
  legalComments: 'eof',
  sourcemap: false,
  // Use the consumer's settings for the whole graph. Otherwise esbuild
  // discovers the linked workspace's development paths in transitive imports
  // and mixes core/src with core/dist, creating two Hook setup contexts.
  tsconfig: join(webRoot, 'tsconfig.json'),
  nodePaths: [join(sourceRoot, 'node_modules')],
  alias: {
    react: join(webRoot, 'node_modules', 'react'),
    'react-dom': join(webRoot, 'node_modules', 'react-dom'),
  },
  define: { 'process.env.NODE_ENV': '"production"' },
  logLevel: 'warning',
});
const inputs = bundle.metafile.inputs;
const upstreamPath = (file) => relative(sourceRoot, resolve(webRoot, file)).split(sep).join('/');
const upstreamPaths = Object.keys(inputs).map(upstreamPath);
const upstreamSourceInputs = upstreamPaths.filter((relativeInput) => {
  // Compiled Prototypes import the compiler's small support modules, which
  // upstream publishes as source. They share no state with the adapter's core.
  return /^packages\/(?:[^/]+\/)+src\//.test(relativeInput)
    && !relativeInput.startsWith('packages/compiler/src/support/');
});
if (upstreamSourceInputs.length) {
  throw new Error(`Browser graph bypassed the pinned public package exports: ${upstreamSourceInputs.join(', ')}`);
}
// 从实际模块图核对编译边界。编译后的组件及其依赖不得加载解释器，
// 只有 pin 逐一列出的未迁移家族还能通过应用入口使用 adapter。
const isRuntime = (file) => /^packages\/(?:adapters\/react|runtime)\//.test(upstreamPath(file))
  || /(?:^|\/)node_modules\/@proto\.ui\/(?:adapter-react|runtime)\//.test(file);
// 同时覆盖视口的宿主绑定，防止通过手势包间接带回解释器。
const compiledInputs = new Set(Object.keys(inputs).filter((file) =>
  file.startsWith('generated/prototypes/') || file === 'src/scroll.tsx'));
for (const file of compiledInputs) {
  for (const dependency of inputs[file].imports) {
    // support 及其宿主模块从 core 导入工具函数，生成组件本身不应直接导入 core。
    if (file.startsWith('generated/prototypes/') && dependency.original === '@proto.ui/core') {
      throw new Error(`Unexpected core import from compiled component: ${file}`);
    }
    if (!dependency.external) compiledInputs.add(dependency.path);
  }
}
const compiledRuntimeInputs = [...compiledInputs].filter(isRuntime);
const forbidden = pin.adopted_families.length ? compiledRuntimeInputs : Object.keys(inputs).filter(isRuntime);
if (forbidden.length) throw new Error(`Unexpected Proto-UI runtime in browser graph: ${forbidden.join(', ')}`);
for (const name of pin.own_prototypes) {
  const component = name.split('-').map(part => part[0].toUpperCase() + part.slice(1)).join('');
  if (!inputs[`generated/prototypes/${component}.ts`]) throw new Error(`Missing compiled component: ${name}`);
}
if (upstreamPaths.some(path => /^packages\/prototypes\/(base|shadcn)\/dist\/tree\//.test(path))) {
  throw new Error('Unexpected runtime Tree in browser graph');
}
if (upstreamPaths.some(path => /^packages\/prototypes\/(base|shadcn)\/dist\/resizable\//.test(path))) {
  throw new Error('Unexpected runtime Resizable in browser graph');
}
if (upstreamPaths.some(path => /^packages\/prototypes\/(base|shadcn)\/dist\/(scroll-area|message-scroller)\//.test(path))) {
  throw new Error('Unexpected runtime ScrollArea or MessageScroller in browser graph');
}
for (const { family, component } of pin.upstream_prototypes) {
  if (!inputs[`generated/prototypes/${component}.ts`] || upstreamPaths.some((path) =>
    path.startsWith(`packages/prototypes/shadcn/dist/${family}/`))) {
    throw new Error(`Expected only compiled browser inputs for ${family}/${component}`);
  }
}
const modules = Object.keys(bundle.metafile.outputs)
  .map((path) => relative(staticDir, resolve(webRoot, path)).split(sep).join('/'))
  .sort();
if (!modules.includes('app.js') || modules.some((name) =>
  name !== 'app.js' && !/^chunks\/[A-Za-z0-9_-]+\.js$/.test(name))) {
  throw new Error('Unexpected browser module output; refusing to publish an incomplete module set');
}

// This exact CLI path was reviewed: the shadcn preset only writes local CSS;
// it does not take the init/add package-manager branches.
run(process.execPath, [join(sourceRoot, 'packages/cli/bin/proto-ui.js'), 'shadcn', '--styles-dir', staticDir], {
  cwd: webRoot,
  stdio: 'inherit',
});
await appendCompiledStyles(webRoot, sourceRoot, staticDir);
copyFileSync(join(webRoot, 'src', 'app.css'), join(staticDir, 'app.css'));
copyFileSync(join(webRoot, 'src', 'theme-bootstrap.js'), join(staticDir, 'theme-bootstrap.js'));
const licenseDir = join(staticDir, 'licenses');
mkdirSync(licenseDir, { recursive: true });
const licenseCopies = [
  [join(sourceRoot, 'LICENSE'), 'PROTO-UI-LICENSE'],
  [join(sourceRoot, 'packages/prototypes/shadcn/THIRD_PARTY_NOTICES.md'), 'SHADCN-NOTICES.md'],
  [join(webRoot, 'node_modules/react/LICENSE'), 'REACT-LICENSE'],
  [join(webRoot, 'node_modules/react-dom/LICENSE'), 'REACT-DOM-LICENSE'],
];
for (const [source, name] of licenseCopies) copyFileSync(source, join(licenseDir, name));

const packageVersion = (relative) => JSON.parse(readFileSync(join(webRoot, relative), 'utf8')).version;
const artifactNames = [
  'theme-bootstrap.js',
  ...modules,
  'app.css',
  'proto-ui-style.css',
  'proto-ui-tokens.generated.css',
  'shadcn-theme.css',
  'licenses/PROTO-UI-LICENSE',
  'licenses/SHADCN-NOTICES.md',
  'licenses/REACT-LICENSE',
  'licenses/REACT-DOM-LICENSE',
];
const artifacts = Object.fromEntries(artifactNames.map((name) => {
  const path = join(staticDir, name);
  return [name, { bytes: statSync(path).size, sha256: sha256(path) }];
}));
const manifest = {
  schema_version: 1,
  upstream: {
    repository: pin.repository,
    commit: pin.commit,
    previous_reviewed_commit: pin.migrated_from,
    lock_sha256: pin.lock_sha256,
    source_checkout: sourceRoot,
    build_receipt: upstreamBuild,
  },
  packages: pin.packages,
  adopted_families: pin.adopted_families,
  // Which way each piece of the UI is realised (decision 0010).
  realisation: {
    compiled: [
      ...pin.own_prototypes.map((prototype) => ({
        prototype,
        owner: 'shenko',
        source: `prototypes/${prototype}.proto.ts`,
        source_sha256: sha256(join(webRoot, 'prototypes', `${prototype}.proto.ts`)),
      })),
      ...pin.upstream_prototypes.map(({ family, prototype, source }) => ({
        prototype,
        owner: 'proto-ui',
        family,
        source,
        source_sha256: sha256(join(sourceRoot, source)),
      })),
    ],
    adapter: pin.adopted_families.map((family) => ({ family })),
    adapted_variants: Object.entries(pin.adapted_variants).map(([prototype, family]) => {
      const source = `prototypes/${prototype}.proto.ts`;
      if (!inputs[source] || !pin.adopted_families.includes(family)) {
        throw new Error(`Unexpected adapted viewport: ${source}`);
      }
      return { prototype, family, source, source_sha256: sha256(join(webRoot, source)) };
    }),
  },
  adoption: {
    runtime: upstreamPaths.includes('packages/adapters/react/dist/index.js') ? '@proto.ui/adapter-react' : null,
    browser_inputs: Object.keys(inputs).length,
    compiled_runtime_inputs: compiledRuntimeInputs,
    style_profile: 'rhea (explicit); no Shadow split profile',
    source_assets: sourceAssets,
    shadcn_provenance: {
      rhea_luma: 'shadcn-ui/ui@25af02b1b467fcd53b63e0c6d6d324c57c16ef18',
      new_york: 'shadcn-ui/ui@02cad61166c4c20edbc8a3f71bd720eed4c1f49b',
      api_baseline: 'shadcn-ui/ui@f31ed81983653919dd4fe77aee4b4859f610f1dc',
    },
  },
  compiler: {
    status: pin.compiler.status,
    runtime_imported: false,
    note: pin.compiler.note,
  },
  toolchain: {
    node: process.version,
    pnpm: '10.32.1',
    esbuild: packageVersion('node_modules/esbuild/package.json'),
    react: packageVersion('node_modules/react/package.json'),
    react_dom: packageVersion('node_modules/react-dom/package.json'),
  },
  web_root: webRoot,
  built_at: new Date().toISOString(),
  artifacts,
};
writeFileSync(join(staticDir, 'build-manifest.json'), `${JSON.stringify(manifest, null, 2)}\n`);
console.log(`Shenko UI built with Proto-UI ${pin.commit}; ${artifactNames.length} hashed assets`);
