import * as React from 'react';
import { text as t } from './messages';
import { Button } from './ui-kit';
import { Icon } from './icons';

const route = '/api/inference/endpoints';
const protocols = [ ['open-ai-completions', 'OpenAI Chat Completions'], ['open-ai-responses', 'OpenAI Responses'], ['anthropic-messages', 'Anthropic Messages'], ['google-generative-ai', 'Google Generative AI'] ] as const;
const methods = ['bearer', 'api_key_header', 'google_api_key', 'none'] as const;
type Connection = { url: string; protocol: typeof protocols[number][0]; auth: typeof methods[number] };
type Saved = { id: string; name: string; connection: Connection; model: string; credential: string | null };
type Settings = { endpoints: Saved[]; selected: string | null };
type Observation = { value: number; source: string } | null;
type Card = { id: string; name: string; context: Observation; max_input: Observation; max_output: Observation; input_usd: Observation; output_usd: Observation; cache_read_usd: Observation; icon_provider: string | null };
type View = { settings: Settings; revision: number; running_model: string | null };

function randomId(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  bytes[6] = (bytes[6] & 15) | 64; bytes[8] = (bytes[8] & 63) | 128;
  const hex = Array.from(bytes, b => b.toString(16).padStart(2, '0')).join('');
  return `${hex.slice(0,8)}-${hex.slice(8,12)}-${hex.slice(12,16)}-${hex.slice(16,20)}-${hex.slice(20)}`;
}

const fresh = (): Saved => ({ id: randomId(), name: '', connection: { url: '', protocol: 'open-ai-completions', auth: 'bearer' }, model: '', credential: null });

function ModelFacts({ card }: { card: Card }) {
  const fields = [ ['endpoint.context', card.context], ['endpoint.inputLimit', card.max_input], ['endpoint.outputLimit', card.max_output],
    ['endpoint.priceIn', card.input_usd], ['endpoint.priceOut', card.output_usd], ['endpoint.priceCache', card.cache_read_usd] ] as const;
  return <dl className="endpoint-facts">{fields.map(([label, value]) => <div key={label}>
    <dt>{t(label)}</dt><dd>{value ? new Intl.NumberFormat(undefined, { maximumSignificantDigits: 10 }).format(value.value) : t('common.unknown')}
      {value && <small>{value.source}</small>}</dd></div>)}</dl>;
}

export function InferenceEndpoints() {
  const [owner, setOwner] = React.useState('');
  const [view, setView] = React.useState<View>();
  const [draft, setDraft] = React.useState<Saved>(fresh);
  const [key, setKey] = React.useState('');
  const [models, setModels] = React.useState<Card[]>();
  const [select, setSelect] = React.useState(false);
  const [busy, setBusy] = React.useState(false);
  const [error, setError] = React.useState('');
  const [notice, setNotice] = React.useState('');
  const request = React.useRef<AbortController | null>(null);
  const saveIntent = React.useRef<string | null>(null);
  React.useEffect(() => () => request.current?.abort(), []);
  function edit(row: Saved, selected: boolean) {
    saveIntent.current = null; setDraft(row); setSelect(selected); setModels(undefined); setKey(''); setError(''); setNotice('');
  }
  function connection(change: Partial<Connection>) {
    setDraft({ ...draft, connection: { ...draft.connection, ...change }, model: '' });
    setModels(undefined); saveIntent.current = null;
  }
  async function action<T>(url: string, body: unknown, receive: (result: T) => void) {
    if (request.current) return;
    const abort = new AbortController(); request.current = abort;
    setBusy(true); setError(''); setNotice('');
    try {
      const response = await fetch(url, { method: body ? 'POST' : 'GET', redirect: 'error', cache: 'no-store', signal: abort.signal,
        headers: { Accept: 'application/json', 'Content-Type': 'application/json', 'x-shenko-admin': owner }, body: body ? JSON.stringify(body) : undefined });
      const result = await response.json();
      if (!response.ok) throw new Error(result.error || `HTTP ${response.status}`);
      receive(result);
    } catch (err) { if (!abort.signal.aborted) setError(err instanceof Error ? err.message : String(err)); }
    finally { if (!abort.signal.aborted) setBusy(false); request.current = null; }
  }
  function load() { void action<View>(route, null, result => { setView(result); const row = result.settings.endpoints.find(r => r.id === result.settings.selected) ?? result.settings.endpoints[0]; edit(row ?? fresh(), Boolean(row && row.id === result.settings.selected)); }); }
  const card = models?.find(row => row.id === draft.model);
  if (!view) return <form className="endpoint-form" onSubmit={e => { e.preventDefault(); load(); }}>
    <label>{t('endpoint.owner')}<input className="input" type="password" autoComplete="off" required value={owner} onChange={e => setOwner(e.target.value)} /></label>
    <button className="btn" type="submit" disabled={busy || !owner}>{t('endpoint.open')}</button>
    {error && <p role="alert" className="is-error">{error}</p>}</form>;
  return <div className="endpoint-form" aria-busy={busy}>
    <fieldset disabled={busy}><legend className="sr-only">{t('endpoint.title')}</legend>
      <div className="endpoint-toolbar"><select className="settings-select" aria-label={t('endpoint.saved')} value={view.settings.endpoints.some(e => e.id === draft.id) ? draft.id : ''} onChange={e => {
        const row = view.settings.endpoints.find(r => r.id === e.target.value); edit(row ?? fresh(), Boolean(row && view.settings.selected === row.id)); }}>
        <option value="">{t('endpoint.new')}</option>{view.settings.endpoints.map(r => <option key={r.id} value={r.id}>{r.name} · {r.model}</option>)}</select>
        <Button variant="outline" size="sm" onClick={load}><Icon name="retry" size={14}/>{t('endpoint.refresh')}</Button></div>
      <label>{t('endpoint.name')}<input className="input" value={draft.name} onChange={e => { setDraft({ ...draft,name:e.target.value }); saveIntent.current=null; }} /></label>
      <label>{t('endpoint.url')}<input className="input is-mono" type="url" placeholder="https://gateway.example/v1" value={draft.connection.url} onChange={e => connection({url:e.target.value})} /></label>
      <div className="endpoint-pair"><label>{t('endpoint.protocol')}<select className="settings-select" value={draft.connection.protocol} onChange={e => connection({protocol:e.target.value as Connection['protocol']})}>
        {protocols.map(([id,name]) => <option value={id} key={id}>{name}</option>)}</select></label>
      <label>{t('endpoint.auth')}<select className="settings-select" value={draft.connection.auth} onChange={e => { setKey(''); connection({auth:e.target.value as Connection['auth']}); }}>
        {methods.map(a => <option value={a} key={a}>{a === 'none' ? t('endpoint.noAuth') : a === 'bearer' ? 'Bearer' : a === 'api_key_header' ? 'x-api-key' : 'x-goog-api-key'}</option>)}</select></label></div>
      {draft.connection.auth !== 'none' && <label>{t('endpoint.key')}<input className="input" type="password" autoComplete="off" placeholder={draft.credential ? t('endpoint.keepKey') : undefined} value={key} onChange={e => { setKey(e.target.value); setModels(undefined); saveIntent.current=null; }} /></label>}
      <Button variant="outline" size="sm" disabled={!draft.connection.url.trim()} onClick={() => void action<{models:Card[]}>(`${route}/probe`, { id:draft.id, connection:draft.connection, key:key || null }, result => {
        setModels(result.models); const selected = result.models.find(m=>m.id===draft.model) ?? result.models[0];
        setDraft({...draft,model:selected?.id ?? ''}); saveIntent.current = null;
        if (!selected) setNotice(t('endpoint.empty'));
      })}><Icon name="search" size={15}/>{t('endpoint.probe')}</Button>
      {(models?.length || draft.model) ? <label>{t('endpoint.model')}<select className="settings-select" value={draft.model} onChange={e => { setDraft({...draft,model:e.target.value}); saveIntent.current=null; }}>
        {models ? models.map(m=><option key={m.id} value={m.id}>{m.id}{m.name !== m.id ? ` · ${m.name}` : ''}</option>) : <option value={draft.model}>{draft.model}</option>}</select></label> : null}
      {card && <><div className="endpoint-model"><Icon name="node" size={18}/>{card.name}</div><ModelFacts card={card}/></>}
      <label className="endpoint-default"><input type="checkbox" checked={select} onChange={e => { setSelect(e.target.checked); saveIntent.current=null; }}/>{t('endpoint.default')}</label>
      <Button variant="outline" size="sm" disabled={!draft.name.trim() || !draft.model || !draft.connection.url.trim()} onClick={() => {
        const origin = saveIntent.current ??= randomId();
        void action<View>(route, { id:draft.id,name:draft.name,connection:draft.connection,model:draft.model,select,key:key || null,expected_revision:view.revision,origin }, result=>{
          setView(result); setKey(''); saveIntent.current=null; const saved=result.settings.endpoints.find(e=>e.id===draft.id); if(saved) setDraft(saved); setNotice(t('endpoint.savedReceipt'));
        });
      }}>{t('endpoint.save')}</Button>
    </fieldset>
    {error && <p role="alert" className="is-error">{error}</p>}{notice && <p role="status">{notice}</p>}
  </div>;
}
