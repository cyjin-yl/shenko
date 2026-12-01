import * as React from 'react';
import { text as t } from './messages';
import { formatBytes } from './composer';
import { Markdown } from './markdown';
import { Icon } from './icons';
import { Button, ScrollBox } from './ui-kit';
import type { FileEntry, FileRoot } from './files-view';

/**
 * Microkernel File Previewer Registry.
 *
 * The file browser core owns only bounded read-only file access and a typed
 * plugin registry (`FilePreviewPlugin`). Built-in reference previewers
 * (text/code/JSON/Markdown, image, audio, video, binary fallback) register
 * through the exact same `registerFilePreviewPlugin()` slot future Cordis /
 * UI plugins (PDF, OXR, 3D, etc.) use, and any plugin can be unregistered or
 * superseded by higher priority.
 */
export interface FileSliceResult {
  bytes: Uint8Array;
  totalBytes: number;
  truncated: boolean;
  mime: string;
}

export interface FilePreviewContext {
  root: FileRoot;
  /** Slash-separated native component IDs naming the file below `root`. */
  filePath: string;
  entry: FileEntry;
  mime: string;
  /** Same-origin bounded content URL (supports HTTP Range for media). */
  contentUrl?: string;
  readSlice: (maxBytes?: number) => Promise<FileSliceResult>;
}

export interface FilePreviewPlugin {
  readonly id: string;
  readonly priority: number;
  supports(entry: FileEntry, mime: string): boolean;
  render(ctx: FilePreviewContext): React.ReactNode;
}

const previewPlugins = new Map<string, FilePreviewPlugin>();

export function registerFilePreviewPlugin(plugin: FilePreviewPlugin): () => void {
  previewPlugins.set(plugin.id, plugin);
  return () => {
    if (previewPlugins.get(plugin.id) === plugin) previewPlugins.delete(plugin.id);
  };
}

export function listFilePreviewPlugins(): FilePreviewPlugin[] {
  return [...previewPlugins.values()].sort(
    (left, right) => right.priority - left.priority || left.id.localeCompare(right.id),
  );
}

export function resolveFilePreviewPlugin(entry: FileEntry, mime: string): FilePreviewPlugin | undefined {
  for (const plugin of listFilePreviewPlugins()) {
    if (plugin.supports(entry, mime)) return plugin;
  }
  return undefined;
}

const TEXT_EXTENSIONS = new Set([
  'txt', 'md', 'markdown', 'json', 'jsonl', 'yaml', 'yml', 'toml', 'ini', 'cfg', 'conf',
  'rs', 'ts', 'tsx', 'js', 'jsx', 'mjs', 'cjs', 'py', 'sh', 'bash', 'zsh', 'css', 'scss',
  'html', 'htm', 'xml', 'svg', 'sql', 'go', 'c', 'h', 'cc', 'cpp', 'hpp', 'java', 'kt',
  'rb', 'php', 'lua', 'vim', 'log', 'csv', 'tsv', 'env', 'gitignore', 'dockerfile', 'lock',
]);

export function guessMimeFromName(name: string): string {
  const lower = name.toLowerCase();
  const dot = lower.lastIndexOf('.');
  const ext = dot > 0 ? lower.slice(dot + 1) : '';
  if (['png'].includes(ext)) return 'image/png';
  if (['jpg', 'jpeg'].includes(ext)) return 'image/jpeg';
  if (['gif'].includes(ext)) return 'image/gif';
  if (['webp'].includes(ext)) return 'image/webp';
  if (['avif'].includes(ext)) return 'image/avif';
  if (['mp3'].includes(ext)) return 'audio/mpeg';
  if (['wav'].includes(ext)) return 'audio/wav';
  if (['ogg', 'opus'].includes(ext)) return 'audio/ogg';
  if (['flac'].includes(ext)) return 'audio/flac';
  if (['m4a'].includes(ext)) return 'audio/mp4';
  if (['mp4', 'm4v', 'mov'].includes(ext)) return 'video/mp4';
  if (['webm'].includes(ext)) return 'video/webm';
  if (['ogv'].includes(ext)) return 'video/ogg';
  if (ext === 'md' || ext === 'markdown') return 'text/markdown';
  if (ext === 'json') return 'application/json';
  if (ext === 'pdf') return 'application/pdf';
  if (TEXT_EXTENSIONS.has(ext) || lower.startsWith('.shenko-')) return 'text/plain';
  return 'application/octet-stream';
}

function isTextMime(mime: string): boolean {
  return mime.startsWith('text/')
    || mime === 'application/json'
    || mime === 'application/yaml'
    || mime === 'application/toml'
    || mime === 'application/xml';
}

function TextPreviewView({ ctx }: { ctx: FilePreviewContext }) {
  const [slice, setSlice] = React.useState<FileSliceResult | null>(null);
  const [error, setError] = React.useState<string | null>(null);
  const [renderedMd, setRenderedMd] = React.useState(ctx.mime === 'text/markdown' || /\.(md|markdown)$/i.test(ctx.entry.name));

  React.useEffect(() => {
    let live = true;
    setSlice(null);
    setError(null);
    setRenderedMd(ctx.mime === 'text/markdown' || /\.(md|markdown)$/i.test(ctx.entry.name));
    ctx.readSlice(64 * 1024).then((result) => {
      if (live) setSlice(result);
    }).catch((reason) => {
      if (live) setError(String(reason?.message ?? reason));
    });
    return () => { live = false; };
  }, [ctx.root.id, ctx.filePath, ctx.entry.id]);

  if (error) return <p className="files-preview-note is-error">{t('files.previewError', { detail: error })}</p>;
  if (!slice) return <p className="files-preview-note">{t('files.previewLoading')}</p>;
  if (slice.totalBytes === 0) return <p className="files-preview-note">{t('files.previewEmpty')}</p>;

  const rawText = new TextDecoder('utf-8', { fatal: false }).decode(slice.bytes);
  const isMarkdown = slice.mime === 'text/markdown' || /\.(md|markdown)$/i.test(ctx.entry.name);
  const isJson = slice.mime === 'application/json' || /\.json$/i.test(ctx.entry.name);
  let displayText = rawText;
  if (isJson && !slice.truncated) {
    try { displayText = JSON.stringify(JSON.parse(rawText), null, 2); } catch { /* keep raw */ }
  }

  return (
    <div className="files-preview-text-wrap">
      {slice.truncated && (
        <p className="files-preview-banner" role="status">
          {t('files.previewTruncated', { shown: formatBytes(slice.bytes.length), total: formatBytes(slice.totalBytes) })}
        </p>
      )}
      {isMarkdown && (
        <div className="files-preview-toolbar">
          <Button variant={renderedMd ? 'outline' : 'ghost'} size="sm" onClick={() => setRenderedMd(true)}>
            {t('files.previewRendered')}
          </Button>
          <Button variant={!renderedMd ? 'outline' : 'ghost'} size="sm" onClick={() => setRenderedMd(false)}>
            {t('files.previewSource')}
          </Button>
        </div>
      )}
      {isMarkdown && renderedMd
        ? <div className="files-preview-md"><Markdown text={displayText} /></div>
        : <pre className="files-preview-code"><code>{displayText}</code></pre>}
    </div>
  );
}

function ImagePreviewView({ ctx }: { ctx: FilePreviewContext }) {
  const [blobUrl, setBlobUrl] = React.useState<string | null>(null);
  const [error, setError] = React.useState<string | null>(null);
  React.useEffect(() => {
    if (ctx.contentUrl) return;
    let live = true;
    let created: string | null = null;
    ctx.readSlice(4 * 1024 * 1024).then((slice) => {
      if (!live) return;
      const copy = new Uint8Array(slice.bytes.byteLength);
      copy.set(slice.bytes);
      created = URL.createObjectURL(new Blob([copy], { type: slice.mime }));
      setBlobUrl(created);
    }).catch((reason) => { if (live) setError(String(reason?.message ?? reason)); });
    return () => { live = false; if (created) URL.revokeObjectURL(created); };
  }, [ctx.contentUrl, ctx.root.id, ctx.filePath]);

  if (error) return <p className="files-preview-note is-error">{t('files.previewError', { detail: error })}</p>;
  const src = ctx.contentUrl ?? blobUrl;
  if (!src) return <p className="files-preview-note">{t('files.previewLoading')}</p>;
  return (
    <div className="files-preview-media">
      <img className="files-preview-image" src={src} alt={ctx.entry.name} />
    </div>
  );
}

function AudioPreviewView({ ctx }: { ctx: FilePreviewContext }) {
  if (!ctx.contentUrl) return <BinaryPreviewView ctx={ctx} />;
  return (
    <div className="files-preview-media">
      <audio className="files-preview-audio" controls preload="metadata" src={ctx.contentUrl} />
    </div>
  );
}

function VideoPreviewView({ ctx }: { ctx: FilePreviewContext }) {
  if (!ctx.contentUrl) return <BinaryPreviewView ctx={ctx} />;
  return (
    <div className="files-preview-media">
      <video className="files-preview-video" controls preload="metadata" src={ctx.contentUrl} />
    </div>
  );
}

function formatHexDump(bytes: Uint8Array): string {
  const lines: string[] = [];
  for (let offset = 0; offset < bytes.length; offset += 16) {
    const chunk = bytes.subarray(offset, offset + 16);
    const hex = Array.from(chunk, (b) => b.toString(16).padStart(2, '0')).join(' ');
    const ascii = Array.from(chunk, (b) => (b >= 32 && b < 127 ? String.fromCharCode(b) : '.')).join('');
    lines.push(`${offset.toString(16).padStart(4, '0')}  ${hex.padEnd(47, ' ')}  ${ascii}`);
  }
  return lines.join('\n');
}

function BinaryPreviewView({ ctx }: { ctx: FilePreviewContext }) {
  const [slice, setSlice] = React.useState<FileSliceResult | null>(null);
  const [error, setError] = React.useState<string | null>(null);
  React.useEffect(() => {
    let live = true;
    setSlice(null);
    setError(null);
    ctx.readSlice(512).then((result) => {
      if (live) setSlice(result);
    }).catch((reason) => {
      if (live) setError(String(reason?.message ?? reason));
    });
    return () => { live = false; };
  }, [ctx.root.id, ctx.filePath, ctx.entry.id]);

  if (error) return <p className="files-preview-note is-error">{t('files.previewError', { detail: error })}</p>;
  if (!slice) return <p className="files-preview-note">{t('files.previewLoading')}</p>;
  if (slice.totalBytes === 0) return <p className="files-preview-note">{t('files.previewEmpty')}</p>;
  return (
    <div className="files-preview-text-wrap">
      <p className="files-preview-banner">
        {t('files.previewBinary', { shown: formatBytes(slice.bytes.length), total: formatBytes(slice.totalBytes) })}
      </p>
      <pre className="files-preview-code is-hex"><code>{formatHexDump(slice.bytes)}</code></pre>
    </div>
  );
}

// Built-in reference preview plugins registered through the same public registry.
registerFilePreviewPlugin({
  id: 'builtin.image',
  priority: 30,
  supports: (_entry, mime) => ['image/png', 'image/jpeg', 'image/gif', 'image/webp', 'image/avif'].includes(mime),
  render: (ctx) => <ImagePreviewView ctx={ctx} />,
});

registerFilePreviewPlugin({
  id: 'builtin.audio',
  priority: 30,
  supports: (_entry, mime) => mime.startsWith('audio/'),
  render: (ctx) => <AudioPreviewView ctx={ctx} />,
});

registerFilePreviewPlugin({
  id: 'builtin.video',
  priority: 30,
  supports: (_entry, mime) => mime.startsWith('video/'),
  render: (ctx) => <VideoPreviewView ctx={ctx} />,
});

registerFilePreviewPlugin({
  id: 'builtin.text',
  priority: 20,
  supports: (entry, mime) => isTextMime(mime) || entry.name.startsWith('.shenko-'),
  render: (ctx) => <TextPreviewView ctx={ctx} />,
});

registerFilePreviewPlugin({
  id: 'builtin.binary',
  priority: -100,
  supports: () => true,
  render: (ctx) => <BinaryPreviewView ctx={ctx} />,
});

export function FilePreviewPane({
  root,
  filePath,
  entry,
  contentUrl,
  readSlice,
  onClose,
}: {
  root: FileRoot;
  filePath: string;
  entry: FileEntry;
  contentUrl?: string;
  readSlice: (maxBytes?: number) => Promise<FileSliceResult>;
  onClose: () => void;
}) {
  const [detectedMime, setDetectedMime] = React.useState<string>(() => guessMimeFromName(entry.name));
  const [sniffedSlice, setSniffedSlice] = React.useState<FileSliceResult | null>(null);

  React.useEffect(() => {
    const initial = guessMimeFromName(entry.name);
    setDetectedMime(initial);
    setSniffedSlice(null);
    if (initial !== 'application/octet-stream') return;
    let live = true;
    readSlice(512).then((slice) => {
      if (!live) return;
      setSniffedSlice(slice);
      if (slice.mime) setDetectedMime(slice.mime);
    }).catch(() => { /* fallback plugin will surface read error */ });
    return () => { live = false; };
  }, [root.id, filePath, entry.id, entry.name, readSlice]);

  const plugin = resolveFilePreviewPlugin(entry, detectedMime);
  const cachedReadSlice = React.useCallback(async (maxBytes?: number) => {
    if (sniffedSlice && (!maxBytes || maxBytes <= sniffedSlice.bytes.length || !sniffedSlice.truncated)) {
      return sniffedSlice;
    }
    return readSlice(maxBytes);
  }, [sniffedSlice, readSlice]);

  const ctx: FilePreviewContext = {
    root,
    filePath,
    entry,
    mime: detectedMime,
    contentUrl,
    readSlice: cachedReadSlice,
  };

  return (
    <aside className="files-preview-pane" aria-label={t('files.preview')}>
      <header className="files-preview-head">
        <div className="files-preview-title-wrap">
          <strong className="files-preview-name" title={entry.name}>{entry.name}</strong>
          <span className="files-preview-meta">
            {formatBytes(entry.bytes)} · {detectedMime}
            {plugin ? ` · ${t('files.previewPlugin', { id: plugin.id })}` : ''}
          </span>
        </div>
        <div className="files-preview-actions">
          {contentUrl && (
            <a className="files-preview-raw" href={contentUrl} target="_blank" rel="noreferrer noopener">
              {t('files.previewOpenRaw')}
            </a>
          )}
          <Button variant="ghost" size="icon" label={t('files.previewClose')} onClick={onClose}>
            <Icon name="close" size={14} />
          </Button>
        </div>
      </header>
      <ScrollBox className="files-preview-scroll" viewportClassName="files-preview-body">
        {plugin ? plugin.render(ctx) : <p className="files-preview-note">{t('files.previewSelectHint')}</p>}
      </ScrollBox>
    </aside>
  );
}
