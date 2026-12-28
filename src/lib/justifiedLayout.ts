import type { AssetSummary } from '../types/api';
import type { GridSource } from './timelineIndex';

export interface LayoutHeaderRow {
  type: 'header';
  key: number;
  label: string;
  year: number;
  month: number;
  count: number;
}

export interface LayoutTile {
  /** Position in the list the rows were computed from. */
  index: number;
  width: number;
  height: number;
}

export interface LayoutMediaRow {
  type: 'row';
  key: number;
  height: number;
  /** Half-open range into the source. No per-photo objects or old metadata retained. */
  start: number;
  end: number;
  header: LayoutHeaderRow;
}

export type JustifiedRow = LayoutHeaderRow | LayoutMediaRow;

export const MIN_ASPECT_RATIO = 0.45;
export const MAX_ASPECT_RATIO = 2.5;
export const DEFAULT_ASPECT_RATIO = 1.333;

const DATE_LABEL_FORMATTER = new Intl.DateTimeFormat('en-US', {
  month: 'short',
  day: 'numeric',
  year: 'numeric',
});

/** Resolves and clamps an asset's aspect ratio into `[0.45, 2.5]`, defaulting to `1.333`. */
export function resolveClampedAspectRatio(asset: AssetSummary): number {
  let raw: number | null = null;
  if (
    asset.aspect_ratio !== null &&
    Number.isFinite(asset.aspect_ratio) &&
    asset.aspect_ratio > 0
  ) {
    raw = asset.aspect_ratio;
  } else if (
    asset.width !== null &&
    asset.height !== null &&
    Number.isFinite(asset.width) &&
    Number.isFinite(asset.height) &&
    asset.width > 0 &&
    asset.height > 0
  ) {
    raw = asset.width / asset.height;
  }

  return clampRatio(raw ?? DEFAULT_ASPECT_RATIO);
}

function clampRatio(ratio: number): number {
  return Number.isFinite(ratio) && ratio > 0
    ? Math.min(MAX_ASPECT_RATIO, Math.max(MIN_ASPECT_RATIO, ratio))
    : DEFAULT_ASPECT_RATIO;
}

function aspectAt(assets: GridSource, index: number): number {
  return Array.isArray(assets)
    ? resolveClampedAspectRatio(assets[index])
    : clampRatio(assets.layout.aspect_ratios[assets.positions?.[index] ?? index]);
}

/** Compute tile dimensions only for a visible row. */
export function layoutRowTiles(row: LayoutMediaRow, assets: GridSource): LayoutTile[] {
  const tiles: LayoutTile[] = [];
  for (let index = row.start; index < row.end; index++) {
    tiles.push({ index, height: row.height, width: aspectAt(assets, index) * row.height });
  }
  return tiles;
}

/**
 * Pack a chronological list in one pass. Only the last row of a day can be incomplete.
 * Day boundaries are local midnights, which can be 23 or 25 hours apart.
 */
export function computeJustifiedRows(
  assets: GridSource,
  containerWidth: number,
  targetRowHeight: number,
  gap: number = 4,
): JustifiedRow[] {
  if (!Number.isFinite(containerWidth) || containerWidth <= 0) return [];
  const count = Array.isArray(assets) ? assets.length : assets.ids.length;
  const safeGap = Number.isFinite(gap) && gap >= 0 ? gap : 4;
  const target = Number.isFinite(targetRowHeight) && targetRowHeight > 0 ? targetRowHeight : 210;
  const rows: JustifiedRow[] = [];
  let header: LayoutHeaderRow | undefined;
  let dayStart = 0;
  let dayEnd = 0;
  let start = 0;
  let sum = 0;

  for (let i = 0; i < count; i++) {
    const time = Array.isArray(assets)
      ? assets[i].capture_at_ms
      : assets.layout.capture_at_ms[assets.positions?.[i] ?? i];
    const dated = time > 0 && time <= 8_640_000_000_000_000;
    if (!header || (dated ? time < dayStart || time >= dayEnd : header.year !== 0)) {
      if (header && start < i) {
        rows.push({ type: 'row', key: start * 2 + 1, height: target, start, end: i, header });
      }
      start = i;
      sum = 0;
      const date = dated ? new Date(time) : null;
      const year = date?.getFullYear() ?? 0;
      const month = date ? date.getMonth() + 1 : 0;
      if (date) {
        dayStart = new Date(year, month - 1, date.getDate()).getTime();
        dayEnd = new Date(year, month - 1, date.getDate() + 1).getTime();
      } else {
        dayStart = dayEnd = 0;
      }
      header = {
        type: 'header',
        key: i * 2,
        label: date ? DATE_LABEL_FORMATTER.format(date) : 'Unknown Date',
        year,
        month,
        count: 0,
      };
      rows.push(header);
    }
    header.count++;
    sum += aspectAt(assets, i);
    const gaps = safeGap * (i - start);
    if (sum * target + gaps >= containerWidth) {
      const height = Math.min(target * 1.5, Math.max(1, Math.max(1, containerWidth - gaps) / sum));
      rows.push({ type: 'row', key: start * 2 + 1, height, start, end: i + 1, header });
      start = i + 1;
      sum = 0;
    }
  }
  if (header && start < count) {
    rows.push({ type: 'row', key: start * 2 + 1, height: target, start, end: count, header });
  }
  return rows;
}

/** Returns the inclusive local end-of-month timestamp in ms for a 1-based month (`1..=12`). */
export function endOfMonthMs(year: number, month: number): number {
  return new Date(year, month, 0, 23, 59, 59, 999).getTime();
}

/**
 * Whether two lists lay out the same: same photos in the same order with the same capture times
 * and shapes. A favourite, title or placeholder change keeps the layout.
 */
export function sameLayoutGeometry(a: GridSource, b: GridSource): boolean {
  if (a === b) return true;
  if (!Array.isArray(a) || !Array.isArray(b)) {
    return (
      !Array.isArray(a) &&
      !Array.isArray(b) &&
      a.ids === b.ids &&
      a.positions === b.positions &&
      a.layout.capture_at_ms === b.layout.capture_at_ms &&
      a.layout.aspect_ratios === b.layout.aspect_ratios
    );
  }
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i += 1) {
    const x = a[i];
    const y = b[i];
    if (x === y) continue;
    if (
      x.id !== y.id ||
      x.capture_at_ms !== y.capture_at_ms ||
      x.aspect_ratio !== y.aspect_ratio ||
      x.width !== y.width ||
      x.height !== y.height
    ) {
      return false;
    }
  }
  return true;
}
