import * as React from 'react';

/**
 * Form drafts for semantic documents, keyed by document and field identity.
 *
 * The IM message window unmounts rows outside the visible range. Uncontrolled
 * document form controls would otherwise forget what the reader typed as soon
 * as their row left the window, so drafts live in a store owned outside the
 * virtualized list. A draft only applies to the document revision it was typed
 * against; submitting the document or switching threads drops the store.
 */
export interface DocumentDraftStore {
  read(scope: string, field: string, revision: string): string | undefined;
  write(scope: string, field: string, revision: string, value: string): void;
  clear(scope: string): void;
}

interface DraftEntry {
  revision: string;
  value: string;
}

const FIELD_SEPARATOR = '\u0000';

/** Identify one document instance inside a thread without leaking across documents. */
export function documentDraftScope(nodeId: string, documentId: string): string {
  return `${nodeId}${FIELD_SEPARATOR}${documentId}`;
}

/** Identify one authored field inside a document form. */
export function documentDraftFieldKey(name: string, label: string, index = 0): string {
  return name || label || `#${index}`;
}

export function createDocumentDraftStore(): DocumentDraftStore {
  const entries = new Map<string, DraftEntry>();
  const keyFor = (scope: string, field: string) => `${scope}${FIELD_SEPARATOR}${field}`;
  return {
    read(scope, field, revision) {
      const entry = entries.get(keyFor(scope, field));
      return entry && entry.revision === revision ? entry.value : undefined;
    },
    write(scope, field, revision, value) {
      entries.set(keyFor(scope, field), { revision, value });
    },
    clear(scope) {
      const prefix = `${scope}${FIELD_SEPARATOR}`;
      for (const key of entries.keys()) {
        if (key.startsWith(prefix)) entries.delete(key);
      }
    },
  };
}

/** The draft store of the surrounding message window, when one exists. */
export const DocumentDraftContext = React.createContext<DocumentDraftStore | null>(null);
