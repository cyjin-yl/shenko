import * as React from "react";
import { text as t } from "./messages";
import { Button, ScrollBox } from "./ui-kit";
import { Markdown } from "./markdown";
import { Icon } from "./icons";

interface Version {
  document_id: string;
  path: string;
  revision: number;
  retired: boolean;
  created_at: number;
  git_commit: string;
  operation_id: string;
  summary: string;
  source_refs: string[];
  provenance: string | null;
}
interface Entry extends Version {
  title: string;
  excerpt?: { preview: string; truncated_before: boolean; truncated_after: boolean; match_visible: boolean };
}
interface Listing { entries: Entry[]; truncated: boolean; total?: number; tree_revision?: number }
type ReadResults = {
  tree: Listing;
  search: Listing;
  revisions: { revisions: Version[]; total?: number; truncated?: boolean };
  read: { document: Entry & { body: string } };
  diff: { diff: string };
};

export async function fetchDocuments<K extends keyof ReadResults>(kind: K, params: string, signal?: AbortSignal): Promise<ReadResults[K]> {
  const suffix = kind === "tree" ? "" : `/${kind}`;
  const response = await fetch(`/api/memory/documents${suffix}?${params}`, { cache: "no-store", signal });
  if (!response.ok) throw new Error(t("documents.failed", { status: String(response.status) }));
  const result = await response.json();
  if (result?.available === false) throw new Error(t("documents.unavailable"));
  const valid = kind === "diff" ? typeof result?.diff === "string"
    : kind === "read" ? typeof result?.document?.body === "string" && Array.isArray(result.document.source_refs)
    : kind === "revisions" ? Array.isArray(result?.revisions)
    : Array.isArray(result?.entries) && typeof result.truncated === "boolean";
  if (result?.available !== true || !valid) throw new Error(t("files.invalidResponse"));
  return result;
}

// A response is visible only for its own selection, even before effect cleanup.
function useRead<K extends keyof ReadResults>(kind: K, params: string | null, refresh = 0): { data?: ReadResults[K]; error?: string } {
  const key = `${kind}:${refresh}:${params}`;
  const [result, setResult] = React.useState<{ key: string; data?: ReadResults[K]; error?: string }>();
  React.useEffect(() => {
    if (params === null) return;
    const controller = new AbortController();
    fetchDocuments(kind, params, controller.signal).then(data => {
      if (!controller.signal.aborted) setResult({ key, data });
    }).catch(error => {
      if (!controller.signal.aborted) setResult({ key, error: String(error.message ?? error) });
    });
    return () => controller.abort();
  }, [kind, params, key]);
  return result?.key === key ? result : {};
}

export function highlight(preview: string, query: string) {
  // SQLite LIKE folds ASCII only. Keep Unicode offsets intact, including emoji.
  const fold = (s: string) => s.replace(/[A-Z]/g, c => c.toLowerCase());
  const at = query ? fold(preview).indexOf(fold(query)) : -1;
  if (at < 0) return [preview, "", ""];
  return [preview.slice(0, at), preview.slice(at, at + query.length), preview.slice(at + query.length)];
}

export function directory(entries: Entry[], prefix: string) {
  const folders = new Set<string>();
  const files: Entry[] = [];
  for (const entry of entries) {
    if (!entry.path.startsWith(prefix)) continue;
    const rest = entry.path.slice(prefix.length);
    const slash = rest.indexOf("/");
    if (slash < 0) files.push(entry);
    else folders.add(rest.slice(0, slash + 1));
  }
  return { folders: [...folders], files };
}

function DocumentList({ entries, prefix = "", query, selected, choose }: {
  entries: Entry[]; prefix?: string; query: string; selected?: string; choose: (entry: Entry) => void;
}) {
  const { folders, files } = query ? { folders: [], files: entries } : directory(entries, prefix);
  return <>
    {folders.map(folder => <details key={folder} className="cog-folder">
      <summary><Icon name="folder" size={14} /> {folder}</summary>
      <DocumentList entries={entries} prefix={prefix + folder} query={query} selected={selected} choose={choose} />
    </details>)}
    {files.map(entry => {
      const excerpt = entry.excerpt;
      const [before, match, after] = highlight(excerpt?.preview ?? "", excerpt?.match_visible ? query : "");
      return <button type="button" key={entry.document_id} className="cog-entry" aria-pressed={selected === entry.document_id} onClick={() => choose(entry)}>
        <span><Icon name="file" size={14} /> {query ? entry.path : entry.path.slice(prefix.length)}</span>
        <small>r{entry.revision} {entry.retired && t("documents.retired")}</small>
        {excerpt && <span className="cog-preview">{excerpt.truncated_before && "…"}{before}{match && <mark>{match}</mark>}{after}{excerpt.truncated_after && "…"}</span>}
      </button>;
    })}
  </>;
}

const RESERVED_DOC_PREFIXES = new Set([".git", ".shenko", ".candidate", ".staging"]);

export function chooseCompareBase(
  versions: readonly Pick<Version, "revision">[],
  to: number,
  manualFrom?: number,
): number | undefined {
  if (manualFrom != null && manualFrom !== to && versions.some(v => v.revision === manualFrom)) {
    return manualFrom;
  }
  const earlier = versions.findLast(v => v.revision < to);
  if (earlier) return earlier.revision;
  const other = versions.find(v => v.revision !== to);
  return other?.revision ?? versions[0]?.revision;
}

export function resolveDocumentLink(currentPath: string, href: string): string | null {
  const trimmed = href.trim();
  if (!trimmed || /^[a-z][a-z0-9+.-]*:/i.test(trimmed) || trimmed.startsWith("/") || trimmed.startsWith("#")) {
    return null;
  }
  const clean = trimmed.split(/[?#]/, 1)[0];
  if (!clean) return null;
  let decoded: string;
  try {
    decoded = decodeURIComponent(clean);
  } catch {
    return null;
  }
  if (decoded.includes("\\") || /[\u0000-\u001f\u007f]/.test(decoded)) return null;
  const base = currentPath.split("/").slice(0, -1);
  for (const segment of decoded.split("/")) {
    if (!segment || segment === ".") continue;
    if (segment === "..") {
      if (base.length === 0) return null;
      base.pop();
      continue;
    }
    base.push(segment);
  }
  if (base.length === 0 || RESERVED_DOC_PREFIXES.has(base[0])) return null;
  const resolved = base.join("/");
  return resolved.length <= 512 ? resolved : null;
}

function RevisionPicker({ versions, value, change, label, exclude }: {
  versions: Version[]; value: number; change: (n: number) => void; label: string; exclude?: number;
}) {
  return <label>{label} <select value={value} onChange={event => change(Number(event.currentTarget.value))}>
    {versions.map(v => <option key={v.revision} value={v.revision} disabled={exclude === v.revision}>r{v.revision} · {new Date(v.created_at).toLocaleDateString()} · {v.summary}</option>)}
  </select></label>;
}

export function mergeRevisionPages<T extends { revision: number }>(existing: T[], incoming: T[]): T[] {
  const byRev = new Map<number, T>();
  for (const item of incoming) byRev.set(item.revision, item);
  for (const item of existing) byRev.set(item.revision, item);
  return [...byRev.values()].sort((a, b) => a.revision - b.revision);
}

export function readerInstanceKey(entry: { document_id: string; revision: number }, generation: number): string {
  return `${entry.document_id}:${entry.revision}:${generation}`;
}

export function clearCancelledExtra<T extends { key: string; loading: boolean }>(
  prev: T | undefined,
  cancelledKey: string,
): T | undefined {
  return prev?.key === cancelledKey ? undefined : prev;
}

export function createNavigationGuard() {
  let token = 0;
  let controller: AbortController | undefined;
  return {
    next() {
      token += 1;
      controller?.abort();
      controller = new AbortController();
      return { token, signal: controller.signal };
    },
    isCurrent(candidate: number) {
      return candidate === token;
    },
    cancel() {
      token += 1;
      controller?.abort();
      controller = undefined;
    },
  };
}

function Reader({ entry, close, openPath, navError, reloadToken }: {
  entry: Entry; close: () => void; openPath: (path: string) => void; navError?: string; reloadToken: number;
}) {
  const [to, setTo] = React.useState(entry.revision);
  const [from, setFrom] = React.useState<number>();
  const [mode, setMode] = React.useState<"markdown" | "raw" | "diff">("markdown");
  const id = new URLSearchParams({ document_id: entry.document_id }).toString();
  const history = useRead("revisions", `${id}&limit=${PAGE_LIMIT}`, reloadToken);
  const [older, setOlder] = React.useState<{ key: string; revisions: Version[]; truncated: boolean; error?: string; loading: boolean }>();
  const revGuard = React.useMemo(createNavigationGuard, []);
  React.useEffect(() => () => revGuard.cancel(), [revGuard]);
  const activeOlder = older?.key === id ? older : undefined;
  const versions = React.useMemo(
    () => mergeRevisionPages(history.data?.revisions ?? [], activeOlder?.revisions ?? []),
    [history.data?.revisions, activeOlder?.revisions],
  );
  const totalRevs = history.data?.total;
  const hasOlderRevs = activeOlder ? activeOlder.truncated : Boolean(history.data?.truncated);
  const loadOlderRevs = React.useCallback(() => {
    if (!history.data || activeOlder?.loading || !hasOlderRevs) return;
    const { token, signal } = revGuard.next();
    setOlder(prev => ({
      key: id,
      revisions: prev?.key === id ? prev.revisions : [],
      truncated: prev?.key === id ? prev.truncated : Boolean(history.data?.truncated),
      loading: true,
    }));
    const offset = versions.length;
    fetchDocuments("revisions", `${id}&limit=${PAGE_LIMIT}&offset=${offset}`, signal)
      .then(next => {
        if (!revGuard.isCurrent(token)) return;
        setOlder(prev => ({
          key: id,
          revisions: mergeRevisionPages(prev?.key === id ? prev.revisions : [], next.revisions),
          truncated: Boolean(next.truncated),
          loading: false,
        }));
      })
      .catch(err => {
        if (!revGuard.isCurrent(token)) return;
        setOlder(prev => ({
          key: id,
          revisions: prev?.key === id ? prev.revisions : [],
          truncated: prev?.key === id ? prev.truncated : Boolean(history.data?.truncated),
          error: String(err.message ?? err),
          loading: false,
        }));
      });
  }, [history.data, activeOlder?.loading, hasOlderRevs, id, revGuard, versions.length]);
  const base = chooseCompareBase(versions, to, from);
  const changeTo = (next: number) => {
    setTo(next);
    if (from === next) setFrom(undefined);
  };
  const read = useRead("read", `${id}&revision=${to}`, reloadToken);
  const delta = useRead("diff", mode === "diff" && base != null ? `${id}&from=${base}&to=${to}` : null, reloadToken);
  const doc = read.data?.document;
  const linkHandler = React.useMemo(
    () => doc ? { resolve: (href: string) => resolveDocumentLink(doc.path, href), open: openPath } : undefined,
    [doc?.path, openPath],
  );
  return <section className="cog-reader">
    <header className="cog-tools">
      <Button size="sm" variant="ghost" onClick={close}>{t("documents.back")}</Button>
      {versions.length > 0 && <RevisionPicker versions={versions} value={to} change={changeTo} label={t("documents.revision")} />}
      {mode === "diff" && base != null && <RevisionPicker versions={versions} value={base} change={setFrom} label={t("documents.compareFrom")} exclude={to} />}
      {hasOlderRevs && <Button size="sm" variant="ghost" disabled={activeOlder?.loading} onClick={loadOlderRevs}>{t("documents.loadMore")}{totalRevs != null ? ` (${versions.length}/${totalRevs})` : ""}</Button>}
      {(["markdown", "raw", "diff"] as const).map(view => <Button key={view} size="sm" variant="ghost" disabled={mode === view || (view === "diff" && versions.length < 2)} onClick={() => setMode(view)}>{t(`documents.${view}`)}</Button>)}
    </header>
    <ScrollBox key={`${mode}:${base}:${to}`} className="cog-scroll" viewportClassName="cog-page">
      {navError && <p role="alert">{navError}</p>}
      {history.error && <p role="alert">{history.error}</p>}
      {activeOlder?.error && <p role="alert">{activeOlder.error}</p>}
      {read.error ? <p role="alert">{read.error}</p> : !doc ? t("common.loading") : <>
        <h2>{doc.path}</h2>
        <div className="cog-badges">
          <span>r{doc.revision} · {new Date(doc.created_at).toLocaleString()}</span>
          {(entry.retired || doc.retired) && <span>{t("documents.retired")}</span>}
          <span title={doc.git_commit}>{doc.git_commit.slice(0, 12)}</span>
          <span title={doc.operation_id}>{doc.summary}</span>
          {doc.provenance && <span>{doc.provenance}</span>}
          {doc.source_refs.map((ref, i) => /^https?:\/\//i.test(ref)
            ? <a key={i} href={ref} target="_blank" rel="noreferrer noopener">{ref}</a>
            : <span key={i}>{t("memory.source", { source: ref })}</span>)}
        </div>
        {mode === "markdown" ? <Markdown text={doc.body} linkHandler={linkHandler} /> : mode === "raw" ? <pre>{doc.body}</pre>
          : delta.error ? <p role="alert">{delta.error}</p> : !delta.data ? t("common.loading")
          : <pre className="cog-diff">{delta.data.diff || t("documents.identical")}</pre>}
      </>}
    </ScrollBox>
  </section>;
}

const PAGE_LIMIT = 200;

export function CognitiveDocuments() {
  const [retired, setRetired] = React.useState(false);
  const [input, setInput] = React.useState("");
  const [query, setQuery] = React.useState("");
  const [pathInput, setPathInput] = React.useState("");
  const [selected, select] = React.useState<Entry>();
  const [navError, setNavError] = React.useState<string>();
  const [refresh, reload] = React.useReducer(n => n + 1, 0);
  const [extra, setExtra] = React.useState<{ key: string; entries: Entry[]; truncated: boolean; error?: string; loading: boolean }>();
  const listKey = `${query ? "search" : "tree"}:${retired}:${query}:${refresh}`;
  const listing = useRead(query ? "search" : "tree", new URLSearchParams({ q: query, include_retired: String(retired), limit: String(PAGE_LIMIT) }).toString(), refresh);
  const { data, error } = listing;
  const activeExtra = extra?.key === listKey ? extra : undefined;
  const entries = React.useMemo(() => {
    if (!data) return [];
    if (query || !activeExtra?.entries.length) return data.entries;
    const seen = new Set(data.entries.map(e => e.document_id));
    return [...data.entries, ...activeExtra.entries.filter(e => !seen.has(e.document_id))];
  }, [data, query, activeExtra]);
  const truncated = activeExtra ? activeExtra.truncated : Boolean(data?.truncated);
  const hasMore = !query && truncated && (data?.total == null || entries.length < data.total);

  const pageGuard = React.useMemo(createNavigationGuard, []);
  React.useEffect(() => () => {
    pageGuard.cancel();
    setExtra(prev => clearCancelledExtra(prev, listKey));
  }, [pageGuard, listKey]);

  const loadMore = React.useCallback(() => {
    if (!data || query || activeExtra?.loading) return;
    const { token, signal } = pageGuard.next();
    const offset = entries.length;
    setExtra(prev => ({
      key: listKey,
      entries: prev?.key === listKey ? prev.entries : [],
      truncated: prev?.key === listKey ? prev.truncated : data.truncated,
      loading: true,
    }));
    const params = new URLSearchParams({ include_retired: String(retired), offset: String(offset), limit: String(PAGE_LIMIT) }).toString();
    fetchDocuments("tree", params, signal).then(next => {
      if (!pageGuard.isCurrent(token)) return;
      if (data.tree_revision != null && next.tree_revision != null && next.tree_revision !== data.tree_revision) {
        reload();
        return;
      }
      setExtra(prev => {
        const prior = prev?.key === listKey ? prev.entries : [];
        return { key: listKey, entries: [...prior, ...next.entries], truncated: next.truncated, loading: false };
      });
    }).catch(err => {
      if (!pageGuard.isCurrent(token)) return;
      setExtra(prev => ({
        key: listKey,
        entries: prev?.key === listKey ? prev.entries : [],
        truncated: prev?.key === listKey ? prev.truncated : data.truncated,
        error: String(err.message ?? err),
        loading: false,
      }));
    });
  }, [data, query, activeExtra?.loading, entries.length, listKey, pageGuard, retired]);

  const [openGeneration, bumpOpenGeneration] = React.useReducer(n => n + 1, 0);
  const navGuard = React.useMemo(createNavigationGuard, []);
  React.useEffect(() => () => navGuard.cancel(), [navGuard]);
  const navigate = React.useCallback((next: Entry | undefined) => {
    navGuard.cancel();
    setNavError(undefined);
    if (next) bumpOpenGeneration();
    select(next);
  }, [navGuard]);

  const openByPath = React.useCallback((rawPath: string) => {
    const trimmed = rawPath.trim();
    if (!trimmed) return;
    const { token, signal } = navGuard.next();
    setNavError(undefined);
    fetchDocuments("read", new URLSearchParams({ path: trimmed }).toString(), signal)
      .then(result => {
        if (!navGuard.isCurrent(token)) return;
        setNavError(undefined);
        bumpOpenGeneration();
        select(result.document);
      })
      .catch(err => {
        if (!navGuard.isCurrent(token)) return;
        const msg = String(err.message ?? err);
        setNavError(msg.includes("404") ? t("documents.linkNotFound", { path: trimmed }) : msg);
      });
  }, [navGuard]);

  return <section className="files-main cog-main" aria-label={t("documents.title")}>
    <div className="cog-tools">
      <strong><Icon name="lock" size={13} /> {t("documents.title")} · {t("files.mode.ro")}</strong>
      <form role="search" onSubmit={event => { event.preventDefault(); navigate(undefined); setQuery(input.trim()); reload(); }}>
        <input className="inspector-search" type="search" aria-label={t("documents.search")} placeholder={t("documents.search")} value={input}
          onChange={event => { setInput(event.currentTarget.value); if (!event.currentTarget.value) { setQuery(""); navigate(undefined); } }} />
        <button className="files-crumb" type="submit" aria-label={t("documents.search")}><Icon name="search" size={15} /></button>
      </form>
      <form onSubmit={event => { event.preventDefault(); openByPath(pathInput); }}>
        <input className="inspector-search" type="text" aria-label={t("documents.openPath")} placeholder={t("documents.openPath")} value={pathInput}
          onChange={event => setPathInput(event.currentTarget.value)} />
        <button className="files-crumb" type="submit">{t("documents.open")}</button>
      </form>
      <label><input type="checkbox" checked={retired} onChange={event => { setRetired(event.currentTarget.checked); navigate(undefined); }} /> {t("documents.includeRetired")}</label>
      <Button size="sm" variant="ghost" onClick={() => { navigate(undefined); reload(); }}>{t("endpoint.refresh")}</Button>
    </div>
    {error ? <p role="alert">{error}</p> : !data ? <p>{t("common.loading")}</p> : <>
      {navError && !selected && <p role="alert">{navError}</p>}
      {activeExtra?.error && <p role="alert">{activeExtra.error}</p>}
      {truncated && <p className="cog-notice" role="status">
        <span>{t("files.truncated")} {data.total != null && `${entries.length} / ${data.total}`}</span>
        {hasMore && <Button size="sm" variant="ghost" disabled={activeExtra?.loading} onClick={loadMore}>{t("documents.loadMore")}</Button>}
      </p>}
      <div className="cog-browser" data-reading={Boolean(selected)}>
        <ScrollBox className="cog-scroll cog-list" viewportClassName="cog-directory">
          {query && <p>{t("documents.results", { query })}</p>}
          {entries.length === 0 ? <p>{t("common.empty")}</p> : <>
            <DocumentList entries={entries} query={query} selected={selected?.document_id} choose={entry => navigate(entry)} />
            {hasMore && <div className="cog-load-more"><Button size="sm" variant="ghost" disabled={activeExtra?.loading} onClick={loadMore}>{t("documents.loadMore")}</Button></div>}
          </>}
        </ScrollBox>
        {selected ? <Reader key={readerInstanceKey(selected, openGeneration)} entry={selected} reloadToken={openGeneration} close={() => navigate(undefined)} openPath={openByPath} navError={navError} /> : <p className="cog-placeholder">{t("documents.choose")}</p>}
      </div>
    </>}
  </section>;
}
