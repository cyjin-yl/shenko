import type { ReadingAnchor } from './projection';

/** Entries the Inspect transcript mounts, and how many one step adds. */
export const WINDOW_ENTRIES = 100;

export interface TranscriptWindow {
  /** The oldest mounted entry; absent before the first render. */
  first?: string;
  /** How many entries are mounted. */
  count: number;
  /** The window reached the oldest entry, so history loaded above it belongs to it. */
  whole: boolean;
}

/**
 * The index of the oldest entry to mount. Every entry stays in state.
 *
 * Removing a row costs about as much as mounting one, so rows leave only when
 * new entries arrive: two for each, until the window is back to its size. While
 * the reader holds a place, nothing leaves. A saved place or selection outside
 * the window widens it, so both can be restored.
 */
export function windowStart(keys: readonly string[], current: TranscriptWindow, held: boolean,
  place?: ReadingAnchor, selected?: string): number {
  const newest = Math.max(0, keys.length - WINDOW_ENTRIES);
  const known = current.first === undefined ? -1 : keys.indexOf(current.first);
  let start = known < 0 ? newest : current.whole && held ? 0 : Math.min(known, newest);
  if (!held && start < newest) {
    const arrived = keys.length - start - current.count;
    start = arrived >= WINDOW_ENTRIES ? newest : Math.min(newest, start + 2 * Math.max(0, arrived));
  }
  if (place) {
    const exact = keys.indexOf(place.entry_key);
    const index = exact >= 0 || !place.prev_entry_key ? exact : keys.indexOf(place.prev_entry_key);
    if (index >= 0) start = Math.min(start, index);
  }
  if (selected) {
    const index = keys.indexOf(selected);
    if (index >= 0) start = Math.min(start, index);
  }
  return start;
}
