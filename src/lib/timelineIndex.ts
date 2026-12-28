import type {
  AssetSummary,
  TimelineLayoutResponse,
  TimelinePlaceholdersResponse,
} from '../types/api';

// A partial or obsolete server or disk response must never take down the grid.
// Validate the columns together in one pass before using them.
export function validLayout(
  value: TimelineLayoutResponse | undefined,
): value is TimelineLayoutResponse {
  if (!value || !Array.isArray(value.ids)) return false;
  const size = value.ids.length;
  if (
    value.total_count !== size ||
    !Array.isArray(value.kind_names) ||
    !value.kind_names.every((kind) => typeof kind === 'string')
  )
    return false;
  for (const column of [
    value.capture_at_ms,
    value.aspect_ratios,
    value.kinds,
    value.flags,
    value.stack_counts,
  ]) {
    if (!Array.isArray(column) || column.length !== size) return false;
  }
  for (const column of [value.placeholder_colors, value.thumb_versions, value.placeholder_hashes]) {
    if (column !== undefined && (!Array.isArray(column) || column.length !== size)) return false;
  }
  for (const sparse of [value.titles, value.durations_ms]) {
    if (!sparse || typeof sparse !== 'object' || Array.isArray(sparse)) return false;
  }
  for (const key in value.titles) if (typeof value.titles[key] !== 'string') return false;
  for (const key in value.durations_ms) if (!Number.isFinite(value.durations_ms[key])) return false;
  for (let i = 0; i < size; i++) {
    if (
      typeof value.ids[i] !== 'string' ||
      !value.ids[i] ||
      !Number.isFinite(value.capture_at_ms[i]) ||
      !Number.isFinite(value.aspect_ratios[i]) ||
      !Number.isInteger(value.flags[i]) ||
      !Number.isInteger(value.stack_counts[i]) ||
      !Number.isInteger(value.kinds[i]) ||
      !value.kind_names[value.kinds[i]]
    )
      return false;
    const hash = value.placeholder_hashes?.[i];
    const rgb = value.placeholder_colors?.[i];
    if (
      (hash != null && typeof hash !== 'string') ||
      (rgb != null && !Number.isFinite(rgb)) ||
      (value.thumb_versions && !Number.isFinite(value.thumb_versions[i]))
    )
      return false;
  }
  return true;
}

/**
 * Keep a full timeline in the server's column format. Only the visible tiles need
 * AssetSummary objects. Edits that change membership keep the original column
 * positions, so even a late preview response still lines up with the right photos.
 */
export interface TimelineIndex {
  layout: TimelineLayoutResponse;
  ids: string[];
  positions?: Uint32Array;
  hidden?: ReadonlyMap<string, 'trash' | 'unfavorite'>;
}

export type GridSource = AssetSummary[] | TimelineIndex;

export function timelineIndex(layout: TimelineLayoutResponse): TimelineIndex {
  return { layout, ids: layout.ids };
}

export function timelineTile({ layout, positions }: TimelineIndex, index: number): AssetSummary {
  const i = positions?.[index] ?? index;
  const flags = layout.flags[i] ?? 0;
  const aspect = layout.aspect_ratios[i] ?? 0;
  return {
    id: layout.ids[i],
    folder_id: '',
    kind: layout.kind_names[layout.kinds[i] ?? 0] ?? 'photo',
    capture_at_ms: layout.capture_at_ms[i] ?? 0,
    width: null,
    height: null,
    duration_ms: layout.durations_ms[i] ?? null,
    aspect_ratio: aspect > 0 ? aspect : null,
    is_favorite: (flags & 1) !== 0,
    deleted_at_ms: null,
    thumb_rel_path: null,
    thumb_ready: true,
    title: layout.titles[i] ?? null,
    rating: null,
    gps_lat: null,
    gps_lon: null,
    geo_city: null,
    geo_country: null,
    camera_model: null,
    stack_count: layout.stack_counts[i] ?? 1,
    stack_has_edited: (flags & 2) !== 0,
    stack_has_raw: (flags & 4) !== 0,
    thumb_v: layout.thumb_versions?.[i],
    placeholder_rgb: layout.placeholder_colors?.[i] ?? null,
    placeholder_hash: layout.placeholder_hashes?.[i] ?? null,
  };
}

function sameColumn<T>(a?: readonly T[], b?: readonly T[]): boolean {
  if (a === b) return true;
  if (!a || !b || a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) if (a[i] !== b[i]) return false;
  return true;
}

function sameEntries<T>(a: Record<string, T>, b: Record<string, T>): boolean {
  if (a === b) return true;
  for (const key in a) if (a[key] !== b[key]) return false;
  for (const key in b) if (b[key] !== a[key]) return false;
  return true;
}

/** Keep previews across inserts, deletions and reordering, never across a thumbnail change. */
function retainPreviews(
  layout: TimelineLayoutResponse,
  prev: TimelineLayoutResponse,
): TimelineLayoutResponse {
  const hashes = prev.placeholder_hashes;
  if (!hashes || layout.placeholder_hashes?.length) return layout;
  if (layout.ids === prev.ids && sameColumn(layout.thumb_versions, prev.thumb_versions)) {
    return { ...layout, placeholder_hashes: hashes };
  }
  // In a chronological list a scan usually changes only a prefix or a few
  // positions. Track just the unresolved IDs, then fill them in a single pass.
  const shift = prev.ids.length - layout.ids.length;
  const unresolved = new Map<string, number>();
  let offset = 0;
  const copy = (i: number, j: number) =>
    layout.thumb_versions?.[i] === prev.thumb_versions?.[j] ? (hashes[j] ?? null) : null;
  const placeholder_hashes = layout.ids.map((id, i) => {
    if (prev.ids[i + offset] === id) return copy(i, i + offset);
    if (prev.ids[i + shift] === id) offset = shift;
    else if (prev.ids[i] === id) offset = 0;
    else if (prev.ids[i + offset + 1] === id) offset++;
    else if (prev.ids[i + offset - 1] === id) offset--;
    else {
      unresolved.set(id, i);
      return null;
    }
    return copy(i, i + offset);
  });
  for (let j = 0; unresolved.size && j < prev.ids.length; j++) {
    const i = unresolved.get(prev.ids[j]);
    if (i === undefined) continue;
    placeholder_hashes[i] = copy(i, j);
    unresolved.delete(prev.ids[j]);
  }
  return { ...layout, placeholder_hashes };
}

/** Reuse rows, viewer IDs and cached layout on a refresh that changed nothing. */
export function refreshTimeline(
  previous: TimelineIndex | null,
  layout: TimelineLayoutResponse,
): TimelineIndex {
  if (previous && previous.layout === layout && !previous.hidden) return previous;
  if (!validLayout(layout)) throw new Error('Could not read the photo list. Refresh to try again.');
  if (!previous) return timelineIndex(layout);
  const prev = previous.layout;
  const sameIds = sameColumn(layout.ids, prev.ids);
  if (sameIds) {
    layout = { ...layout, ids: prev.ids };
    if (
      sameColumn(layout.capture_at_ms, prev.capture_at_ms) &&
      sameColumn(layout.aspect_ratios, prev.aspect_ratios)
    ) {
      layout.capture_at_ms = prev.capture_at_ms;
      layout.aspect_ratios = prev.aspect_ratios;
      if (
        !previous.hidden &&
        layout.ids_fingerprint === prev.ids_fingerprint &&
        layout.total_count === prev.total_count &&
        sameColumn(layout.flags, prev.flags) &&
        sameColumn(layout.stack_counts, prev.stack_counts) &&
        sameColumn(layout.kinds, prev.kinds) &&
        sameColumn(layout.kind_names, prev.kind_names) &&
        sameColumn(layout.thumb_versions, prev.thumb_versions) &&
        sameColumn(layout.placeholder_colors, prev.placeholder_colors) &&
        (!layout.placeholder_hashes?.length ||
          sameColumn(layout.placeholder_hashes, prev.placeholder_hashes)) &&
        sameEntries(layout.titles, prev.titles) &&
        sameEntries(layout.durations_ms, prev.durations_ms)
      ) {
        // The server revision can change without changing the visible columns.
        if (layout.cacheTag !== prev.cacheTag) {
          return { ...previous, layout: { ...prev, cacheTag: layout.cacheTag } };
        }
        return previous;
      }
    }
  }
  return timelineIndex(retainPreviews(layout, prev));
}

/** A photo with no generated ThumbHash cannot benefit from another full-library request. */
export function needsTimelinePreviews(layout: TimelineLayoutResponse): boolean {
  const hashes = layout.placeholder_hashes;
  for (let i = 0; i < layout.ids.length; i++) {
    if (!hashes?.[i] && ((layout.flags[i] & 8) !== 0 || !layout.ids_fingerprint)) return true;
  }
  return false;
}

/** The fingerprint covers order and thumbnail versions, including rows hidden since the request. */
export function withTimelinePreviews(
  index: TimelineIndex,
  previews: TimelinePlaceholdersResponse,
): TimelineIndex {
  const { layout } = index;
  if (
    !previews ||
    previews.ids_fingerprint !== layout.ids_fingerprint ||
    !Array.isArray(previews.hashes) ||
    previews.hashes.length !== layout.ids.length ||
    sameColumn(layout.placeholder_hashes, previews.hashes)
  )
    return index;
  return { ...index, layout: { ...layout, placeholder_hashes: previews.hashes } };
}

function filterTimeline(
  layout: TimelineLayoutResponse,
  hidden: ReadonlyMap<string, 'trash' | 'unfavorite'>,
): TimelineIndex {
  if (!hidden.size) return timelineIndex(layout);
  const ids = new Array<string>(layout.ids.length - hidden.size);
  const positions = new Uint32Array(ids.length);
  for (let i = 0, j = 0; i < layout.ids.length; i++) {
    if (hidden.has(layout.ids[i])) continue;
    ids[j] = layout.ids[i];
    positions[j++] = i;
  }
  return { layout, ids, positions, hidden };
}

/**
 * Update only columns shown in the grid. One pass even for a large selection.
 * A newly favourited photo outside a favourites-only index needs a server refresh.
 */
export function patchTimeline(
  index: TimelineIndex,
  ids: readonly string[],
  patch: Partial<AssetSummary> | 'trash',
  favoritesOnly = false,
): TimelineIndex | 'reload' {
  const { layout } = index;
  if (!ids.length) return index;
  let flags = layout.flags;
  let titles = layout.titles;
  let hidden: Map<string, 'trash' | 'unfavorite'> | undefined;
  const apply = (i: number) => {
    const id = layout.ids[i];
    const reason = index.hidden?.get(id);
    if (reason === 'trash') return;
    if (patch === 'trash') {
      (hidden ??= new Map(index.hidden)).set(id, 'trash');
      return;
    }
    if (patch.is_favorite !== undefined) {
      const favorite = patch.is_favorite;
      if (favoritesOnly && (favorite ? reason === 'unfavorite' : !reason)) {
        hidden ??= new Map(index.hidden);
        if (favorite) hidden.delete(id);
        else hidden.set(id, 'unfavorite');
      }
      if (Boolean(flags[i] & 1) !== favorite) {
        if (flags === layout.flags) flags = flags.slice();
        flags[i] = favorite ? flags[i] | 1 : flags[i] & ~1;
      }
    }
    if (patch.title !== undefined && (titles[i] ?? null) !== patch.title) {
      if (titles === layout.titles) titles = { ...titles };
      if (patch.title === null) delete titles[i];
      else titles[i] = patch.title;
    }
  };
  let missing = false;
  if (ids.length === 1) {
    const i = layout.ids.indexOf(ids[0]);
    if (i >= 0) apply(i);
    else missing = true;
  } else {
    const wanted = new Set(ids);
    for (let i = 0; i < layout.ids.length && wanted.size > 0; i++) {
      if (wanted.delete(layout.ids[i])) apply(i);
    }
    missing = wanted.size > 0;
  }
  if (missing && favoritesOnly && patch !== 'trash' && patch.is_favorite) return 'reload';
  // A pending local change is never proof of what the server would return.
  const next =
    flags === layout.flags && titles === layout.titles
      ? layout
      : { ...layout, flags, titles, cacheTag: undefined };
  if (hidden) return filterTimeline(next, hidden);
  return next === layout ? index : { ...index, layout: next };
}
