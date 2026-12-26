import { readFileSync, realpathSync } from 'node:fs';

const pin = JSON.parse(
  readFileSync(new URL('./upstream-pin.json', import.meta.url), 'utf8')
) as {
  own_prototypes: string[];
  upstream_prototypes: { source: string; component: string }[];
};

function upstreamSource(source: string) {
  if (source === 'packages/prototypes/base/src/tabs/trigger.proto.ts') {
    // shadcn 通过包导入 Base，编译入口也须用同一物理路径，共享 Tabs 上下文。
    return realpathSync(new URL('./node_modules/@proto.ui/prototypes-base/src/tabs/trigger.proto.ts', import.meta.url));
  }
  const match = /^packages\/prototypes\/(shadcn|liquid-glass)\/(src\/(?:[\w-]+\/)+[\w-]+\.proto\.ts)$/.exec(source);
  if (!match || (match[1] === 'liquid-glass' && match[2] !== 'src/button/button.proto.ts')) {
    throw new Error(`Unexpected upstream Prototype source: ${source}`);
  }
  return `node_modules/@proto.ui/prototypes-${match[1]}/${match[2]}`;
}

/** Shenko's own and selected upstream Prototypes, compiled to React before each check and build. */
export default {
  target: 'react',
  minimumReact: '19.2',
  project: 'prototypes/tsconfig.json',
  outDir: 'generated/prototypes',
  components: [
    ...pin.own_prototypes.map((name) => ({ source: `prototypes/${name}.proto.ts` })),
    ...pin.upstream_prototypes.map(({ source, component }) => ({
      source: upstreamSource(source),
      name: component,
    })),
  ],
};
