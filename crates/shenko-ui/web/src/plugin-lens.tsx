import * as React from 'react';
import { preferredLocale, text as t } from './messages';
import { RichDocument, type DocumentNodeView } from './document-view';
import { Markdown } from './markdown';
import { Note, ScrollBox } from './ui-kit';
import { syncPluginLenses } from './slots';

const LIST_MS = 60_000;
const PAGE_MS = 10_000;

/** Run `load` now, on return to the page, and every `every` ms while it is visible. */
function useVisiblePoll(load: (signal: AbortSignal) => Promise<void>, every: number, key: unknown): void {
  React.useEffect(() => {
    const abort = new AbortController();
    let timer: ReturnType<typeof setTimeout> | undefined;
    let running = false;
    const run = async () => {
      clearTimeout(timer);
      if (running || document.hidden) return;
      running = true;
      await load(abort.signal).catch(() => undefined);
      running = false;
      if (!abort.signal.aborted) timer = setTimeout(run, every);
    };
    void run();
    document.addEventListener('visibilitychange', run);
    return () => { abort.abort(); clearTimeout(timer); document.removeEventListener('visibilitychange', run); };
  }, [key, every]);
}

/** Plugins come and go while the page is open; an unreadable list changes nothing. */
export function usePluginLenses(live: boolean): void {
  useVisiblePoll(async (signal) => {
    if (!live) return;
    const response = await fetch('/api/lenses', { cache: 'no-store', signal });
    const { items } = await response.json();
    if (response.ok && Array.isArray(items)) syncPluginLenses(items);
  }, LIST_MS, live);
}

/** What the plugin sends, drawn with the shell's document components. */
export function PluginLens({ plugin, title }: { plugin: string; title: string }) {
  const [nodes, setNodes] = React.useState<DocumentNodeView[]>();
  const [error, setError] = React.useState<string>();
  useVisiblePoll(async (signal) => {
    try {
      const response = await fetch(`/api/lenses/${encodeURIComponent(plugin)}?locale=${preferredLocale()}`, { cache: 'no-store', signal });
      const page = await response.json();
      if (!response.ok) throw new Error(page.error ?? `HTTP ${response.status}`);
      setNodes(page.nodes);
      setError(undefined);
    } catch (failure) {
      if (!signal.aborted) setError(failure instanceof Error ? failure.message : String(failure));
    }
  }, PAGE_MS, plugin);
  return (
    <section className="page plugin-page" aria-label={title} aria-busy={!nodes && !error}>
      <ScrollBox className="page-scroll" viewportClassName="page-viewport">
        <div className="page-column">
          {error && <Note tone="error" text={t('plugin.pageUnavailable', { error })} />}
          {nodes
            ? <RichDocument nodes={nodes} options={[]} actionRefs={[]} onAction={() => undefined} renderMarkdown={(markdown) => <Markdown text={markdown} />} />
            : !error && <p className="muted" role="status">{t('plugin.pageLoading')}</p>}
        </div>
      </ScrollBox>
    </section>
  );
}
