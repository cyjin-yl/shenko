import { readFileSync } from 'node:fs';

const pin = JSON.parse(
  readFileSync(new URL('./upstream-pin.json', import.meta.url), 'utf8')
) as {
  own_prototypes: string[];
  upstream_prototypes: { source: string; component: string }[];
};

const upstreamPackage = 'node_modules/@proto.ui/prototypes-shadcn/';
const upstreamPrefix = 'packages/prototypes/shadcn/';
for (const entry of pin.upstream_prototypes) {
  if (!entry.source.startsWith(upstreamPrefix)) {
    throw new Error(`Unexpected upstream Prototype source: ${entry.source}`);
  }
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
      source: `${upstreamPackage}${source.slice(upstreamPrefix.length)}`,
      name: component,
    })),
  ],
};
