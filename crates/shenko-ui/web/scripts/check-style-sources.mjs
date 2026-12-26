import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdirSync, mkdtempSync, readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { appendCompiledStyles } from './compiled-styles.mjs';

const webRoot = dirname(dirname(fileURLToPath(import.meta.url)));
const staticDir = join(webRoot, '..', 'src', 'static');
const upstream = process.env.PROTO_UI_SOURCE;
if (!upstream) throw new Error('PROTO_UI_SOURCE must name the pinned Proto-UI checkout');

const linked = spawnSync(process.execPath, [join(webRoot, 'build.mjs'), '--link-only'], {
  cwd: webRoot,
  encoding: 'utf8',
  timeout: 120000,
});
if (linked.status !== 0) throw new Error(linked.stderr || linked.stdout || 'Proto-UI link failed');

const generated = join(webRoot, 'generated');
mkdirSync(generated, { recursive: true });
const out = mkdtempSync(join(generated, 'style-source-check-'));
const cli = spawnSync(process.execPath, [
  join(upstream, 'packages', 'cli', 'bin', 'proto-ui.js'),
  'shadcn',
  '--styles-dir', out,
], { cwd: webRoot, encoding: 'utf8', timeout: 120000 });
if (cli.status !== 0) throw new Error(cli.stderr || cli.stdout || 'style generation failed');
await appendCompiledStyles(webRoot, upstream, out);

const sha256 = (path) => createHash('sha256').update(readFileSync(path)).digest('hex');
const pairs = [
  [join(webRoot, 'src', 'app.css'), join(staticDir, 'app.css'), 'authored app.css copy'],
  [join(out, 'proto-ui-style.css'), join(staticDir, 'proto-ui-style.css'), 'Proto-UI style entry'],
  [join(out, 'proto-ui-tokens.generated.css'), join(staticDir, 'proto-ui-tokens.generated.css'), 'Proto-UI tokens'],
  [join(out, 'shadcn-theme.css'), join(staticDir, 'shadcn-theme.css'), 'shadcn theme'],
];
const mismatches = [];
for (const [source, artifact, label] of pairs) {
  const sourceHash = sha256(source);
  const artifactHash = sha256(artifact);
  if (sourceHash !== artifactHash) {
    mismatches.push({ label, source, artifact, sourceSha256: sourceHash, artifactSha256: artifactHash });
  }
}
if (mismatches.length) {
  console.error(JSON.stringify({ passed: false, mismatches }, null, 2));
  process.exit(1);
}
console.log(JSON.stringify({
  passed: true,
  checked: pairs.map(([, artifact, label]) => ({ label, artifact, sha256: sha256(artifact) })),
}, null, 2));
