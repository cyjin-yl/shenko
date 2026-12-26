import { appendFileSync, readFileSync, realpathSync } from 'node:fs';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

/** Use the pin's palette and utility order, restricted to the compiled button. */
export async function appendCompiledStyles(webRoot, upstream, out) {
  const load = (path) => import(pathToFileURL(realpathSync(join(upstream, path))).href);
  const [{ default: ts }, { renderThemeCss }, { renderProtoStyleTokenCss }, { DRAFT_FAMILY_STYLE_TOKENS }] = await Promise.all([
    import('typescript'),
    load('packages/prototypes/liquid-glass/src/theme.ts'),
    load('packages/cli/dist/services/proto-style-css.js'),
    load('packages/cli/src/generated/draft-family-style-tokens.ts'),
  ]);
  // The emitted module contains all branches, including reduced motion and high contrast.
  const file = join(webRoot, 'generated/prototypes/LiquidGlassButton.ts');
  const source = ts.createSourceFile(file, readFileSync(file, 'utf8'), ts.ScriptTarget.Latest);
  const words = new Set();
  function collect(node) {
    if (ts.isStringLiteralLike(node)) {
      for (const word of node.text.split(/\s+/)) words.add(word);
    } else {
      ts.forEachChild(node, collect);
    }
  }
  collect(source);
  const tokens = DRAFT_FAMILY_STYLE_TOKENS['liquid-glass'].filter((token) => words.has(token));
  const styles = renderProtoStyleTokenCss(tokens);
  if (!tokens.length || styles.includes('Unsupported Proto UI style tokens:')) {
    throw new Error('Incomplete Liquid Glass button styles from the pinned CLI');
  }
  const theme = renderThemeCss({
    lightSelector: '.im-latest',
    darkSelector: ':root[data-theme="dark"] .im-latest',
  });
  // The adapter publishes data-pui-style. React publishes the same tokens as
  // classes. Scope every rule, including the CLI reset, to the compiled root.
  const output = join(out, 'proto-ui-tokens.generated.css');
  appendFileSync(output, theme);
  appendFileSync(output, styles.replaceAll('[data-pui-style', '.im-latest[class'));
}
