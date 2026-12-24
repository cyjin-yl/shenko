import { text as t } from './messages';
import * as React from 'react';
import type { PendingAttachment, UiNode } from './projection';
import { Icon } from './icons';
import { Button, ProtoTextarea, ScrollBox, type Emit } from './ui-kit';

/// Pasted text longer than this becomes a text attachment instead of filling
/// the input: the owner's words stay byte-exact and the input stays usable.
export const LONG_PASTE_CHARS = 4000;

export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(bytes < 10 * 1024 ? 1 : 0)} KB`;
  return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
}

interface ComposerProps { node: UiNode; emit: Emit; variant?: 'stream' | 'im' }

/** Every projection carries a new node. Text that streams in elsewhere leaves
 * this one the same, and the editor is among the most expensive controls. */
export const Composer = React.memo(ComposerView, (previous: ComposerProps, next: ComposerProps) =>
  previous.emit === next.emit && previous.variant === next.variant
  && JSON.stringify([previous.node.action_refs, previous.node.props]) === JSON.stringify([next.node.action_refs, next.node.props]));

function ComposerView({ node, emit, variant = 'stream' }: ComposerProps) {
  const draftAction = node.action_refs[0];
  const appendAction = node.action_refs[1];
  const append = node.props.append_action as string;
  const canSend = Boolean(node.props.append_enabled) && appendAction === append;
  // One send, with no mode to choose. The subject reads the message as soon
  // as it can, and until then the message can still be changed.
  const editing = node.props.editing as { late: boolean } | undefined;
  const cancelEdit = () => emit('composer', node.props.cancel_edit_action as string);
  const latest = node.props.edit_latest as { node_id: string; action: string } | undefined;
  const editor = React.useRef<HTMLDivElement>(null);
  React.useEffect(() => {
    if (!editing) return;
    const input = editor.current?.querySelector('textarea');
    input?.focus();
    input?.setSelectionRange(input.value.length, input.value.length);
  }, [Boolean(editing)]);
  const submit = () => {
    if (canSend) emit('composer', appendAction);
  };
  const demo = node.props.demo === true;
  const attachments = (node.props.attachments ?? []) as PendingAttachment[];
  const attachAction = node.props.attach_action as string | undefined;
  const canAttach = node.props.attach_enabled === true && Boolean(attachAction);
  const fileInput = React.useRef<HTMLInputElement>(null);
  const attach = (files: File[]) => {
    if (canAttach && attachAction && files.length) emit('composer', attachAction, { files });
  };
  const reason = demo
    ? t('composer.demoReason')
    : node.props.connection !== 'online'
      ? t('composer.offlineReason')
      : !node.props.subject_bound
        ? t('composer.bindingReason')
        : node.props.append_offered !== true
          ? t('composer.unavailableReason')
          : null;
  return (
    <footer
      className={`composer composer-${variant}`}
      hidden={node.props.hidden}
      onDragOver={(event) => { if (canAttach && event.dataTransfer.types.includes('Files')) event.preventDefault(); }}
      onDrop={(event) => {
        if (!canAttach || !event.dataTransfer.files.length) return;
        event.preventDefault();
        attach(Array.from(event.dataTransfer.files));
      }}
    >
      {editing && (
        <div className="composer-editing" role="status">
          <span>{t(editing.late ? 'composer.editingLate' : 'composer.editing')}</span>
          <button type="button" className="text-action" onClick={cancelEdit}>{t('common.cancel')}</button>
        </div>
      )}
      {variant === 'im' ? (
        <>
          <button
            type="button"
            className="composer-attach"
            aria-label={t('composer.attach')}
            title={t('composer.attach')}
            disabled={!canAttach}
            onClick={() => fileInput.current?.click()}
          ><Icon name="plus" size={18} /></button>
          <input
            ref={fileInput}
            type="file"
            multiple
            hidden
            onChange={(event) => { attach(Array.from(event.currentTarget.files ?? [])); event.currentTarget.value = ''; }}
          />
        </>
      ) : null}
      <div className="composer-card">
        {attachments.length > 0 && (
          <ScrollBox orientation="horizontal" className="composer-files-scroll">
            <ul className="composer-files" aria-label={t('composer.attachments')}>
              {attachments.map((item) => (
                <li key={item.local_id} className={`composer-file is-${item.status}`} title={item.error ?? item.name}>
                  {item.preview
                    ? <img className="composer-file-thumb" src={item.preview} alt="" />
                    : <span className="composer-file-icon"><Icon name="file" size={18} /></span>}
                  <span className="composer-file-text">
                    <span className="composer-file-name">{item.name}</span>
                    <span className="composer-file-meta">
                      {item.status === 'uploading' ? t('composer.uploading')
                        : item.status === 'failed' ? t('composer.uploadFailed')
                        : formatBytes(item.bytes)}
                    </span>
                  </span>
                  <button
                    type="button"
                    className="composer-file-remove"
                    aria-label={t('composer.removeAttachment', { name: item.name })}
                    onClick={() => emit('composer', node.props.detach_action as string, { local_id: item.local_id })}
                  ><Icon name="close" size={12} /></button>
                </li>
              ))}
            </ul>
          </ScrollBox>
        )}
        <div
          className="composer-editor"
          ref={editor}
          id="composer-editor"
          onPasteCapture={(event) => {
            if (!canAttach) return;
            const files = Array.from(event.clipboardData.files);
            if (files.length) {
              event.preventDefault();
              attach(files);
              return;
            }
            const pasted = event.clipboardData.getData('text/plain');
            if (pasted.length > LONG_PASTE_CHARS) {
              event.preventDefault();
              attach([new File([pasted], t('composer.pastedTextName'), { type: 'text/plain' })]);
            }
          }}
          onKeyDownCapture={(event) => {
            if (event.nativeEvent.isComposing) return;
            if (event.key === 'Enter' && !event.shiftKey) {
              event.preventDefault();
              submit();
            } else if (event.key === 'Escape') {
              event.stopPropagation();
              if (editing) cancelEdit();
              else if (node.props.draft) emit('composer', draftAction, { value: '' });
              else (event.target as HTMLElement).blur();
            } else if (event.key === 'ArrowUp' && latest) {
              event.preventDefault();
              emit(latest.node_id, latest.action);
            }
          }}
        >
          <ProtoTextarea
            ariaLabel={demo ? t('composer.demoLabel') : t('composer.appendLabel')}
            value={node.props.draft}
            rows={2}
            readOnly={demo}
            placeholder={demo ? t('composer.demoPlaceholder') : variant === 'im' ? t('composer.messagePlaceholder') : t('composer.placeholder')}
            className="composer-input"
            onValueChange={(detail) => emit('composer', draftAction, { value: detail.value })}
          />
        </div>
        <div className="composer-bar">
          <span className="composer-hint">
            {reason ?? t('composer.hint')}
          </span>
          <Button
            variant="default"
            size="icon"
            place="send"
            label={t('composer.send')}
            disabled={!canSend}
            onClick={submit}
          ><Icon name="send" /></Button>
        </div>
      </div>
    </footer>
  );
}
