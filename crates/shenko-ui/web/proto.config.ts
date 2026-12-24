/** Shenko's own Prototypes, compiled to React before each check and build. */
export default {
  target: 'react',
  minimumReact: '19.2',
  project: 'prototypes/tsconfig.json',
  outDir: 'generated/prototypes',
  components: ['button', 'toggle', 'disclosure-root', 'disclosure-trigger', 'disclosure-content', 'message-bubble', 'transport-badge']
    .map((name) => ({ source: `prototypes/${name}.proto.ts` })),
};
