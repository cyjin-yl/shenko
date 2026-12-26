/** Visible-range bookkeeping for long IM transcripts. */

export interface WindowRange {
  /** First mounted item index. */
  start: number;
  /** One past the last mounted item index. */
  end: number;
}

export interface WindowAnchor {
  startKey?: string;
  endKey?: string;
  /** The range reached the newest item, so later messages join without losing the tail. */
  tail: boolean;
  /** The previous mounted count, used when a boundary item disappears. */
  count: number;
}

export interface KeyedItem {
  key: string;
}

export const MESSAGE_WINDOW_INITIAL = 60;
export const MESSAGE_WINDOW_OVERSCAN = 600;

export function initialWindow(total: number, count = MESSAGE_WINDOW_INITIAL): WindowRange {
  const size = Math.max(1, Math.floor(Number.isFinite(count) ? count : MESSAGE_WINDOW_INITIAL));
  const length = Math.max(0, Math.floor(Number.isFinite(total) ? total : 0));
  return { start: Math.max(0, length - size), end: length };
}

export function prefixOffsets(heights: readonly number[]): number[] {
  const prefix = new Array<number>(heights.length + 1);
  prefix[0] = 0;
  for (let index = 0; index < heights.length; index++) {
    const height = heights[index];
    const value = typeof height === 'number' && Number.isFinite(height) && height > 0 ? height : 0;
    prefix[index + 1] = prefix[index] + value;
  }
  return prefix;
}

/** First item index whose bottom is past `offset`. */
function itemAt(prefix: readonly number[], offset: number): number {
  let low = 0;
  let high = prefix.length - 1;
  while (low < high) {
    const middle = (low + high) >> 1;
    if (prefix[middle + 1] > offset) high = middle;
    else low = middle + 1;
  }
  return low;
}

/** First boundary index whose prefix offset is at least `offset`. */
function boundaryAt(prefix: readonly number[], offset: number): number {
  let low = 0;
  let high = prefix.length - 1;
  while (low < high) {
    const middle = (low + high) >> 1;
    if (prefix[middle] >= offset) high = middle;
    else low = middle + 1;
  }
  return low;
}

/**
 * Items intersecting the viewport plus overscan. `start` is the item whose box
 * contains the first visible pixel; `end` is exclusive.
 */
export function visibleWindow(
  prefix: readonly number[],
  scrollStart: number,
  viewport: number,
  overscan = MESSAGE_WINDOW_OVERSCAN,
): WindowRange {
  const total = Math.max(0, prefix.length - 1);
  if (total === 0) return { start: 0, end: 0 };
  const scroll = Number.isFinite(scrollStart) ? scrollStart : 0;
  const height = Number.isFinite(viewport) && viewport > 0 ? viewport : 0;
  const margin = Number.isFinite(overscan) && overscan > 0 ? overscan : 0;
  const startPx = Math.max(0, scroll - margin);
  const endPx = Math.max(startPx, scroll + height + margin);
  const start = Math.min(total - 1, Math.max(0, itemAt(prefix, startPx)));
  const end = Math.max(start + 1, Math.min(total, boundaryAt(prefix, endPx)));
  return { start, end };
}

/** Resolve the mounted keys against a changed item list (prepends keep the same rows). */
export function resolveWindow(
  items: readonly KeyedItem[],
  anchor: WindowAnchor | null,
  indexByKey?: ReadonlyMap<string, number>,
): WindowRange {
  const total = items.length;
  if (total === 0) return { start: 0, end: 0 };
  if (!anchor) return initialWindow(total);
  const count = Math.max(1, Math.floor(Number.isFinite(anchor.count) ? anchor.count : MESSAGE_WINDOW_INITIAL));
  const find = (key: string | undefined) => {
    if (key === undefined) return -1;
    return indexByKey ? (indexByKey.get(key) ?? -1) : items.findIndex((item) => item.key === key);
  };
  let start = find(anchor.startKey);
  let endIndex = find(anchor.endKey);
  if (start < 0 && endIndex < 0) return initialWindow(total);
  if (start < 0) start = Math.max(0, endIndex - count + 1);
  let end: number;
  if (anchor.tail) end = total;
  else if (endIndex >= 0) end = endIndex + 1;
  else end = Math.min(total, start + count);
  if (end <= start) end = Math.min(total, start + 1);
  if (start >= total) start = Math.max(0, total - 1);
  return { start, end: Math.max(start + 1, Math.min(total, end)) };
}

export function windowAnchor(items: readonly KeyedItem[], range: WindowRange): WindowAnchor {
  const total = items.length;
  const start = Math.max(0, Math.min(total, range.start));
  const end = Math.max(start, Math.min(total, range.end));
  return {
    startKey: items[start]?.key,
    endKey: items[end - 1]?.key,
    tail: end >= total && end > start,
    count: Math.max(1, end - start),
  };
}

/**
 * Keep the target mounted when a reveal request names a row outside the window.
 */
export function includeIndex(range: WindowRange, total: number, index: number): WindowRange {
  if (index < 0 || index >= total) return range;
  if (index >= range.start && index < range.end) return range;
  return { start: index, end: index + 1 };
}

/**
 * Adopt an active reveal target as the persistent window anchor. Once the
 * reveal request clears, the target row stays mounted instead of falling back
 * to the previous anchor and dropping focus.
 */
export function adoptRevealAnchor(
  items: readonly KeyedItem[],
  anchor: WindowAnchor | null,
  index: number,
  indexByKey?: ReadonlyMap<string, number>,
): WindowAnchor {
  const resolved = resolveWindow(items, anchor, indexByKey);
  return windowAnchor(items, includeIndex(resolved, items.length, index));
}

/**
 * Mounted row segments: the visible range plus individually pinned indices
 * such as active text-selection endpoints. Pinned rows outside the range stay
 * mounted as separate segments so a selection spanning far-apart rows never
 * forces every row in between to mount.
 */
export function windowSegments(
  range: WindowRange,
  total: number,
  pinned: readonly number[] = [],
): WindowRange[] {
  const length = Math.max(0, Math.floor(Number.isFinite(total) ? total : 0));
  const start = Math.max(0, Math.min(length, Math.floor(Number.isFinite(range.start) ? range.start : 0)));
  const end = Math.max(start, Math.min(length, Math.floor(Number.isFinite(range.end) ? range.end : start)));
  const intervals: WindowRange[] = [];
  if (end > start) intervals.push({ start, end });
  for (const value of pinned) {
    if (!Number.isInteger(value) || value < 0 || value >= length) continue;
    intervals.push({ start: value, end: value + 1 });
  }
  intervals.sort((left, right) => left.start - right.start || left.end - right.end);
  const segments: WindowRange[] = [];
  for (const interval of intervals) {
    const last = segments[segments.length - 1];
    if (last && interval.start <= last.end) {
      if (interval.end > last.end) last.end = interval.end;
    } else {
      segments.push({ ...interval });
    }
  }
  return segments;
}

/** Vertical spacer heights before each mounted segment and after the last one. */
export function segmentGaps(
  prefix: readonly number[],
  total: number,
  segments: readonly WindowRange[],
): { before: number[]; after: number } {
  const length = Math.max(0, Math.min(total, prefix.length - 1));
  const before: number[] = [];
  let cursor = 0;
  for (const segment of segments) {
    const start = Math.max(0, Math.min(length, segment.start));
    const end = Math.max(start, Math.min(length, segment.end));
    before.push(Math.max(0, (prefix[start] ?? 0) - (prefix[cursor] ?? 0)));
    cursor = Math.max(cursor, end);
  }
  const all = prefix[length] ?? 0;
  return { before, after: Math.max(0, all - (prefix[cursor] ?? 0)) };
}

export function spacerHeights(
  prefix: readonly number[],
  total: number,
  range: WindowRange,
): { top: number; bottom: number } {
  const start = Math.max(0, Math.min(total, range.start));
  const end = Math.max(start, Math.min(total, range.end));
  const all = prefix[total] ?? 0;
  return {
    top: Math.max(0, prefix[start] ?? 0),
    bottom: Math.max(0, all - (prefix[end] ?? 0)),
  };
}
