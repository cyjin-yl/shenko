import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { build } from 'esbuild';

const webRoot = fileURLToPath(new URL('../', import.meta.url));
const srcDir = join(webRoot, 'src');

const compiledMessages = await build({
  stdin: {
    contents: "export { message, resolveMessage } from './src/messages.ts';",
    resolveDir: webRoot,
    sourcefile: 'messages-audit.mjs',
  },
  bundle: true,
  write: false,
  format: 'esm',
  platform: 'neutral',
});
const { message, resolveMessage } = await import(
  `data:text/javascript;base64,${Buffer.from(compiledMessages.outputFiles[0].text).toString('base64')}`
);

const CJK_OR_FULLWIDTH = /[\u4e00-\u9fff（）【】：；，。]/;

test('non-catalog UI sources contain no hardcoded CJK strings outside demo data', () => {
  const exempt = new Set(['messages.ts', 'demo-controller.ts', 'demo-fixtures.ts']);
  const hits = [];
  for (const name of readdirSync(srcDir).sort()) {
    if (!/\.tsx?$/.test(name) || exempt.has(name)) continue;
    const lines = readFileSync(join(srcDir, name), 'utf8').split('\n');
    lines.forEach((line, index) => {
      const stripped = line.replace(/\/\/.*$/, '').replace(/\/\*.*?\*\//g, '');
      if (CJK_OR_FULLWIDTH.test(stripped)) {
        hits.push(`${name}:${index + 1}: ${line.trim()}`);
      }
    });
  }
  assert.deepEqual(hits, [], `Unexpected hardcoded CJK in UI source:\n${hits.join('\n')}`);
});

test('English locale resolves all shell, inspector, timeline, and files labels without CJK leakage', () => {
  const checks = [
    message('common.open'),
    message('common.withdraw'),
    message('common.colon'),
    message('common.listSep'),
    message('work.details'),
    message('receipt.retrySame'),
    message('shell.shortcut', { key: 1 }),
    message('inspector.attentionTitle'),
    message('inspector.attentionTasks', { count: 2 }),
    message('inspector.attentionOpen'),
    message('inspector.summaryTasks', { active: 2, total: 5 }),
    message('inspector.openThread'),
    message('inspector.emptyAuxiliary', { roots: 0, namespaces: 0 }),
    message('inspector.runtimeBuild'),
    message('inspector.capabilities'),
    message('files.searchPlaceholder'),
    message('files.recent'),
    message('files.itemsCount', { count: 4 }),
    message('files.filteredCount', { shown: 2, total: 4 }),
    message('files.badge.ro'),
    message('files.badge.rw'),
    message('files.badge.cow'),
    message('files.badge.offline'),
    message('files.statusReadonly'),
    message('files.noMatches'),
    message('shell.pendingDecision'),
    message('tasks.searchPlaceholder'),
    message('tasks.scope.recent'),
    message('tasks.scope.live'),
    message('tasks.scope.topics'),
    message('tasks.scope.archive'),
    message('tasks.liveSection'),
    message('tasks.lineageSection'),
    message('tasks.archiveHeader'),
    message('tasks.archiveMeta', { count: 3 }),
    message('tasks.bucket.live'),
    message('tasks.bucket.today'),
    message('tasks.bucket.week'),
    message('tasks.bucket.month'),
    message('tasks.bucket.monthsAgo', { months: 2 }),
    message('tasks.bucket.older'),
    message('tasks.teamMembers', { count: 2 }),
    message('tasks.noLive'),
    message('tasks.noArchive'),
    message('tasks.noMatches'),
    message('tasks.searchHits', { count: 3 }),
    message('im.searchPlaceholder'),
    message('im.scope.all'),
    message('im.scope.chats'),
    message('im.scope.agents'),
    message('im.section.activeAgents'),
    message('im.section.channels'),
    message('im.section.recentAgents'),
    message('im.section.archivedAgents'),
    message('im.noMatches'),
    message('memory.searchPlaceholder'),
    message('memory.noMatches'),
    message('widgets.searchPlaceholder'),
    message('widgets.scope.recent'),
    message('widgets.scope.live'),
    message('widgets.scope.pinned'),
    message('widgets.scope.archive'),
    message('widgets.scope.index'),
    message('widgets.section.pinned'),
    message('widgets.section.recent'),
    message('widgets.section.archive'),
    message('widgets.section.index'),
    message('widgets.archiveMeta', { count: 2 }),
    message('widgets.pin'),
    message('widgets.unpin'),
    message('widgets.wider'),
    message('widgets.compact'),
    message('widgets.open'),
    message('widgets.menu'),
    message('widgets.sizeGroup'),
    message('widgets.size.strip'),
    message('widgets.size.square'),
    message('widgets.size.tall'),
    message('widgets.size.wide'),
    message('widgets.size.large'),
    message('widgets.moveFront'),
    message('widgets.resetLayout'),
    message('widgets.resizeGrip'),
    message('widgets.liveSubtitle', { live: 5, total: 8 }),
    message('widgets.draftHint'),
    message('widgets.safeModeHint'),
    message('widgets.noPinned'),
    message('widgets.noLive'),
    message('widgets.noArchive'),
    message('widgets.noMatches'),
    message('widgets.searchHits', { count: 2 }),
    message('taskState.subjectRoot'),
    message('taskState.supersededRoot'),
    message('taskRole.publication'),
    message('inspect.reasoning'),
    message('inspect.inputs'),
    message('inspect.blockedTitle'),
    message('files.preview'),
    message('files.previewTruncated', { shown: '64 KB', total: '2 MB' }),
    message('memory.sectionIntents'),
    message('memory.providerMissing'),
    message('memory.openInFiles'),
    message('config.searchPlaceholder'),
    message('config.authLocal'),
    message('config.hotReload'),
    message('config.restartRequired'),
  ];
  for (const item of checks) {
    const rendered = resolveMessage(item, 'en');
    assert.ok(rendered.length > 0, `Empty en translation for ${item.message_id}`);
    assert.equal(CJK_OR_FULLWIDTH.test(rendered), false, `CJK leaked in en for ${item.message_id}: ${rendered}`);
  }
});

test('InspectorLayout stays domain-neutral without duplicate lens tabs or cross-lens pending decision banners', () => {
  const layout = readFileSync(join(srcDir, 'inspector-layout.tsx'), 'utf8');
  assert.doesNotMatch(layout, /inspector-seg/);
  assert.doesNotMatch(layout, /inspector-attention/);
  assert.doesNotMatch(layout, /pendingDecision/);
});

test('composed scroll projection hides WebKit scrollbars and ReadingViewport opts into composed projection', () => {
  const uiKit = readFileSync(join(srcDir, 'ui-kit.tsx'), 'utf8');
  const css = readFileSync(join(srcDir, 'app.css'), 'utf8');
  assert.match(uiKit, /asScrollSurface\(\)\.configure\(\{\s*anchor:\s*\{\s*mode:\s*'off'\s*\},\s*projection:\s*'composed'\s*\}\)/);
  assert.match(css, /\[data-pui-scroll-projection="composed"\]::-webkit-scrollbar\s*\{[^}]*display:\s*none/);
  // Apple HIG / native-feel invariants: overlay scrollbars hidden at rest,
  // chrome keeps default arrow cursor, no pulsing status dot halo, no gradient avatars.
  assert.match(css, /\.sk-scrollbar,\s*\.timeline-scrollbar\s*\{[^}]*opacity:\s*0/);
  assert.match(css, /\[data-pui-style~="cursor-pointer"\][^{]*\{[^}]*cursor:\s*default/);
  assert.doesNotMatch(css, /@keyframes\s+avatar-live/);
  assert.doesNotMatch(css, /\.monogram[^{]*linear-gradient/);
  assert.doesNotMatch(css, /text-transform:\s*uppercase/);
});
