// @vitest-environment jsdom
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import {
  togglePhotoFavorite,
  pendingFavorite,
  saveFavoriteSelection,
} from '../src/lib/favoriteEdits';
import {
  publishAssetPatch,
  subscribeAssetPatches,
  subscribeFavoriteBatches,
} from '../src/lib/assetPatches';
import { clearProfileMemory } from '../src/lib/profileCache';
import { TimelineView } from '../src/components/views/TimelineView';
import { FavoritesView } from '../src/components/views/FavoritesView';
import { JustifiedTimeline } from '../src/components/JustifiedTimeline';
import {
  needsTimelinePreviews,
  patchTimeline,
  refreshTimeline,
  timelineIndex,
  timelineTile,
  withTimelinePreviews,
  type TimelineIndex,
} from '../src/lib/timelineIndex';
import { sameLayoutGeometry, computeJustifiedRows } from '../src/lib/justifiedLayout';
import { useAppStore } from '../src/store/useAppStore';
import type { TimelineLayoutResponse, UserPublic } from '../src/types/api';

const mockSetAssetFavorite = vi.fn();
const mockSetAssetsFavorite = vi.fn();
const mockTrashAssets = vi.fn();
const mockListAlbums = vi.fn();
const mockAddAlbumAssets = vi.fn();

vi.mock('../src/lib/api', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../src/lib/api')>();
  return {
    ...actual,
    setAssetFavorite: (...args: unknown[]) => mockSetAssetFavorite(...args),
    setAssetsFavorite: (...args: unknown[]) => mockSetAssetsFavorite(...args),
    trashAssets: (...args: unknown[]) => mockTrashAssets(...args),
    listAlbums: (...args: unknown[]) => mockListAlbums(...args),
    addAlbumAssets: (...args: unknown[]) => mockAddAlbumAssets(...args),
  };
});

const admin: UserPublic = {
  id: 'u-admin',
  username: 'ian',
  display_name: 'Ian',
  role: 'admin',
  avatar_color: '#4a4a4a',
};

function layout(n: number): TimelineLayoutResponse {
  const ids = Array.from({ length: n }, (_, i) => `id-${i}`);
  return {
    total_count: n,
    ids,
    capture_at_ms: ids.map((_, i) => 1_763_500_000_000 - i * 60_000),
    aspect_ratios: ids.map((_, i) => (i % 2 ? 1.5 : 0)),
    kinds: ids.map((_, i) => (i === 2 ? 1 : 0)),
    kind_names: ['photo', 'video'],
    flags: ids.map((_, i) => (i === 1 ? 1 : 0)),
    stack_counts: ids.map(() => 1),
    durations_ms: { '2': 5000 },
    titles: { '3': 'Beach' },
    thumb_versions: ids.map(() => 1),
    placeholder_colors: ids.map(() => 0x112233),
    ids_fingerprint: 'fp',
  };
}

const expand = (index: TimelineIndex) => index.ids.map((_, i) => timelineTile(index, i));

function change(
  index: TimelineIndex,
  ...args: Parameters<typeof patchTimeline> extends [TimelineIndex, ...infer Rest] ? Rest : never
) {
  const result = patchTimeline(index, ...args);
  if (result === 'reload') throw new Error('Unexpected reload');
  return result;
}

describe('timeline refresh', () => {
  it('recognises a refresh that changed nothing', () => {
    const l = layout(6);
    const shown = timelineIndex({ ...l, placeholder_hashes: l.ids.map(() => 'h') });
    expect(refreshTimeline(shown, l)).toBe(shown);
    expect(refreshTimeline(shown, { ...l, flags: l.flags.map(() => 0) })).not.toBe(shown);
    expect(refreshTimeline(shown, { ...l, titles: { '3': 'Lake' } })).not.toBe(shown);
    expect(refreshTimeline(shown, { ...l, titles: {} })).not.toBe(shown);
    expect(refreshTimeline(shown, { ...l, durations_ms: {} })).not.toBe(shown);
    expect(refreshTimeline(shown, { ...l, thumb_versions: l.ids.map(() => 2) })).not.toBe(shown);
    expect(refreshTimeline(shown, layout(5))).not.toBe(shown);
  });

  it('keeps known placeholders for the same thumbnail, also when photos shift', () => {
    const l = layout(6);
    const shown = timelineIndex({
      ...l,
      placeholder_hashes: l.ids.map((id) => `h-${id}`),
    });
    // A new photo at the top shifts every tile; one thumbnail was regenerated.
    const next: TimelineLayoutResponse = {
      ...l,
      total_count: l.ids.length + 1,
      ids: ['new', ...l.ids],
      capture_at_ms: [1_763_600_000_000, ...l.capture_at_ms],
      aspect_ratios: [1, ...l.aspect_ratios],
      kinds: [0, ...l.kinds],
      flags: [0, ...l.flags],
      stack_counts: [1, ...l.stack_counts],
      durations_ms: {},
      titles: {},
      thumb_versions: [1, 1, 1, 1, 2, 1, 1],
      placeholder_colors: [null, ...l.placeholder_colors!],
    };
    const assets = expand(refreshTimeline(shown, next));
    expect(assets.map((a) => a.placeholder_hash)).toEqual([
      null,
      'h-id-0',
      'h-id-1',
      'h-id-2',
      null,
      'h-id-4',
      'h-id-5',
    ]);
  });

  it('retains matching previews even for a large rearrangement and rejects incomplete layout responses', () => {
    const l = layout(300);
    const before = timelineIndex({ ...l, placeholder_hashes: l.ids.map((id) => 'preview-' + id) });
    const ids = [...l.ids].reverse();
    const after = refreshTimeline(before, { ...l, ids });
    expect(after.layout.placeholder_hashes).toEqual(ids.map((id) => 'preview-' + id));
    expect(() => refreshTimeline(before, { ...l, flags: [] })).toThrow(
      'Could not read the photo list',
    );
    expect(() => refreshTimeline(before, { ...l, total_count: 12 })).toThrow(
      'Could not read the photo list',
    );
  });

  it('matches late previews after trash and ignores other orders and versions', () => {
    const index = timelineIndex(layout(3));
    const hashes = ['a', 'b', 'c'];
    const previews = { ids_fingerprint: 'fp', hashes };
    const shown = withTimelinePreviews(index, previews);
    expect(shown.ids).toBe(index.ids);
    expect(expand(shown).map((a) => a.placeholder_hash)).toEqual(hashes);
    expect(withTimelinePreviews(shown, previews)).toBe(shown);
    expect(withTimelinePreviews(index, { ...previews, ids_fingerprint: 'new' })).toBe(index);
    expect(withTimelinePreviews(index, { ...previews, hashes: [] })).toBe(index);
    const afterTrash = change(index, ['id-1'], 'trash');
    expect(
      expand(withTimelinePreviews(afterTrash, previews)).map((a) => a.placeholder_hash),
    ).toEqual(['a', 'c']);
    expect(expand(afterTrash)[1]).toMatchObject({ kind: 'video', duration_ms: 5000 });
  });

  it('only requests previews for tiles with a missing, generated hash', () => {
    const l = layout(4);
    expect(needsTimelinePreviews(l)).toBe(false);
    l.flags[2] |= 8;
    expect(needsTimelinePreviews(l)).toBe(true);
    l.placeholder_hashes = [null, null, 'ready', null];
    expect(needsTimelinePreviews(l)).toBe(false);
  });

  it('keeps tile order through bulk unfavourite, undo in another order, trash and title edits', () => {
    const base = layout(6);
    base.flags.fill(15);
    const initial = timelineIndex(base);
    const removed = change(initial, ['id-0', 'id-2', 'id-1', 'id-2'], { is_favorite: false }, true);
    expect(removed.ids).toEqual(['id-3', 'id-4', 'id-5']);
    expect(base.flags).toEqual(Array(6).fill(15));
    const edited = change(removed, ['id-3'], { title: 'Edited' });
    expect(timelineTile(edited, 0).title).toBe('Edited');
    expect(edited.layout.flags).toBe(removed.layout.flags);
    expect(sameLayoutGeometry(removed, edited)).toBe(true);
    const trashed = change(edited, ['id-1', 'id-4', 'unknown'], 'trash');
    const back = change(trashed, ['id-2', 'id-0', 'id-1'], { is_favorite: true }, true);
    expect(back.ids).toEqual(['id-0', 'id-2', 'id-3', 'id-5']);
    expect(timelineTile(back, 1)).toMatchObject({
      is_favorite: true,
      stack_has_raw: true,
      stack_has_edited: true,
    });
    expect(change(back, ['id-1', 'id-4'], 'trash')).toBe(back);
    expect(patchTimeline(back, ['unknown'], { is_favorite: true }, true)).toBe('reload');
    expect(patchTimeline(back, back.ids, { is_favorite: true }, true)).toBe(back);
    expect(refreshTimeline(back, base).ids).toEqual(base.ids);
  });

  it('lays out compact columns and expanded summaries identically, including after removal', () => {
    const l = layout(1000);
    const index = change(timelineIndex(l), ['id-1', 'id-2', 'id-256', 'id-900'], 'trash');
    const expanded = expand(index);
    for (const [width, height] of [
      [360, 130],
      [1700, 210],
    ]) {
      expect(computeJustifiedRows(index, width, height)).toEqual(
        computeJustifiedRows(expanded, width, height),
      );
    }
    const first = timelineIndex(l);
    const refreshed = refreshTimeline(first, { ...layout(1000), titles: { '1': 'new' } });
    expect(sameLayoutGeometry(first, refreshed)).toBe(true);
    expect(refreshed.ids).toBe(first.ids);
    expect(sameLayoutGeometry(index, refreshed)).toBe(false);
  });

  it('keeps the layout when only a favourite or title changes', () => {
    const items = expand(timelineIndex(layout(4)));
    const fav = items.slice();
    fav[1] = { ...items[1], is_favorite: true, title: 'x' };
    expect(sameLayoutGeometry(items, fav)).toBe(true);
    const reshaped = items.slice();
    reshaped[1] = { ...items[1], aspect_ratio: 0.5 };
    expect(sameLayoutGeometry(items, reshaped)).toBe(false);
    expect(sameLayoutGeometry(items, items.slice(1))).toBe(false);
  });
});

describe('timeline grid updates', () => {
  beforeEach(() => {
    mockSetAssetFavorite.mockReset().mockResolvedValue(undefined);
    mockSetAssetsFavorite
      .mockReset()
      .mockImplementation(async (ids: string[]) => ({ confirmed: ids }));
    mockListAlbums.mockReset();
    mockAddAlbumAssets.mockReset();
    mockTrashAssets.mockReset().mockResolvedValue({ trashed_count: 1 });
    useAppStore.setState({
      user: admin,
      initialized: true,
      authenticated: true,
      libraryRevision: 0,
      searchActive: false,
    });
  });

  const tiles = () =>
    expand(timelineIndex(layout(3))).map((a, i) => ({ ...a, title: `Photo ${i}` }));

  it('does not move the viewer when an earlier trash request finishes', () => {
    const store = useAppStore.getState;
    store().openLightbox('c', ['a', 'b', 'c'], 42);
    store().removeLightboxAsset('a');
    expect(store().lightboxAssetIds).toEqual(['b', 'c']);
    expect(store().lightboxAssetId).toBe('c');
    expect(store().lightboxInitialTimestampSec).toBe(42);
    store().removeLightboxAsset('other');
    expect(store().lightboxAssetId).toBe('c');
    store().removeLightboxAsset('c');
    expect(store().lightboxAssetId).toBe('b');
    store().closeLightbox();
  });

  it('coalesces live stars by their final value without a timeline refresh or a second write', () => {
    vi.useFakeTimers();
    const changed = vi.fn();
    const stop = subscribeFavoriteBatches(changed);
    try {
      const { applyWsEvent } = useAppStore.getState();
      const live = (ids: string[], value: boolean) =>
        applyWsEvent({ type: 'favorites_changed', asset_ids: ids, is_favorite: value });
      live(['a', 'b', 'c'], true);
      live(['b'], false);
      live(['a'], true);
      expect(changed).not.toHaveBeenCalled();
      vi.advanceTimersByTime(100);
      expect(changed.mock.calls).toEqual([
        [['a', 'c'], true],
        [['b'], false],
      ]);
      expect(useAppStore.getState().libraryRevision).toBe(0);
      expect(mockSetAssetFavorite).not.toHaveBeenCalled();
      expect(mockSetAssetsFavorite).not.toHaveBeenCalled();
      live(['next'], true);
      clearProfileMemory();
      vi.advanceTimersByTime(100);
      expect(changed).toHaveBeenCalledTimes(2);
    } finally {
      stop();
      vi.useRealTimers();
    }
  });

  it('keeps local edits visible until confirmed, then shows a newer change from another window', async () => {
    vi.useFakeTimers();
    const changed = vi.fn();
    const stop = subscribeFavoriteBatches(changed);
    let finish!: () => void;
    mockSetAssetFavorite.mockReturnValueOnce(
      new Promise<void>((resolve) => {
        finish = resolve;
      }),
    );
    try {
      const first = togglePhotoFavorite('a', false);
      const { applyWsEvent } = useAppStore.getState();
      applyWsEvent({ type: 'favorites_changed', asset_ids: ['a', 'b'], is_favorite: true });
      applyWsEvent({ type: 'favorites_changed', asset_ids: ['a'], is_favorite: false });
      vi.advanceTimersByTime(100);
      expect(changed.mock.calls).toEqual([[['b'], true]]);
      expect(pendingFavorite('a')).toBe(true);
      finish();
      await first;
      vi.advanceTimersByTime(100);
      expect(changed.mock.calls).toEqual([
        [['b'], true],
        [['a'], false],
      ]);
      expect(mockSetAssetFavorite).toHaveBeenCalledTimes(1);
    } finally {
      stop();
      vi.useRealTimers();
    }
  });

  it('does not replay a stale live update between two taps on the same star', async () => {
    vi.useFakeTimers();
    let finish!: () => void;
    mockSetAssetFavorite.mockReturnValueOnce(
      new Promise<void>((resolve) => {
        finish = resolve;
      }),
    );
    const changed = vi.fn();
    const stop = subscribeFavoriteBatches(changed);
    try {
      const first = togglePhotoFavorite('a', false);
      useAppStore
        .getState()
        .applyWsEvent({ type: 'favorites_changed', asset_ids: ['a'], is_favorite: true });
      void togglePhotoFavorite('a', true);
      finish();
      await first;
      vi.advanceTimersByTime(100);
      expect(mockSetAssetFavorite.mock.calls).toEqual([
        ['a', true],
        ['a', false],
      ]);
      expect(changed).not.toHaveBeenCalled();
    } finally {
      stop();
      vi.useRealTimers();
    }
  });

  it('serializes rapid favorite taps and rolls back only to a confirmed state', async () => {
    let finish!: () => void;
    mockSetAssetFavorite
      .mockReturnValueOnce(
        new Promise<void>((r) => {
          finish = r;
        }),
      )
      .mockRejectedValueOnce(new Error('Offline'));
    const changes: boolean[] = [];
    const stop = subscribeAssetPatches((_id, patch) => changes.push(patch.is_favorite!));
    try {
      const first = togglePhotoFavorite('id-0', false);
      void togglePhotoFavorite('id-0', true);
      expect(mockSetAssetFavorite).toHaveBeenCalledTimes(1);
      expect(pendingFavorite('id-0')).toBe(false);
      finish();
      await first;
      expect(mockSetAssetFavorite.mock.calls).toEqual([
        ['id-0', true],
        ['id-0', false],
      ]);
      expect(changes).toEqual([true, false, true]);
      expect(pendingFavorite('id-0')).toBeUndefined();
    } finally {
      stop();
    }
  });

  it('delivers a batch to the current grid when the original selection is gone', async () => {
    let finish!: (result: { confirmed: string[] }) => void;
    mockSetAssetsFavorite.mockReturnValueOnce(
      new Promise((r) => {
        finish = r;
      }),
    );
    const first = vi.fn();
    const next = vi.fn();
    const before = render(<JustifiedTimeline assets={tiles()} onAssetsUpdated={first} />);
    fireEvent.click(screen.getAllByRole('button', { name: 'Select item' })[0]);
    const bar = screen.getByRole('region', { name: 'Bulk selection actions' });
    fireEvent.click(within(bar).getByRole('button', { name: /Favorite/ }));
    expect(mockSetAssetsFavorite).toHaveBeenCalledTimes(1);
    before.unmount();
    render(<JustifiedTimeline assets={tiles()} onAssetsUpdated={next} />);
    await act(async () => finish({ confirmed: ['id-0'] }));
    expect(first).not.toHaveBeenCalled();
    expect(next).toHaveBeenCalledWith(['id-0'], { is_favorite: true });
    expect(next).toHaveBeenCalledTimes(1);
  });

  it('keeps a later tap visible and rolls back to the actual batch confirmation if the tap fails', async () => {
    let release!: (result: { confirmed: string[] }) => void;
    mockSetAssetsFavorite.mockReturnValueOnce(
      new Promise((r) => {
        release = r;
      }),
    );
    mockSetAssetFavorite.mockRejectedValueOnce(new Error('Offline'));
    const singles = vi.fn(),
      batches = vi.fn();
    const stop = subscribeAssetPatches(singles);
    const stopBatch = subscribeFavoriteBatches(batches);
    try {
      const save = saveFavoriteSelection(['a', 'b'], true);
      const toggle = togglePhotoFavorite('a', false);
      void togglePhotoFavorite('a', true);
      expect(pendingFavorite('a')).toBe(false);
      expect(mockSetAssetFavorite).not.toHaveBeenCalled();
      release({ confirmed: ['a', 'b'] });
      await Promise.all([save, toggle]);
      expect(batches.mock.calls).toEqual([[['b'], true]]);
      expect(singles.mock.calls.map(([, patch]) => patch.is_favorite)).toEqual([true, false, true]);
      expect(mockSetAssetFavorite.mock.calls).toEqual([['a', false]]);
      expect(pendingFavorite('a')).toBeUndefined();
    } finally {
      stop();
      stopBatch();
    }
  });

  it('orders overlapping selections after an individual save without delaying unrelated photos', async () => {
    let release!: () => void;
    mockSetAssetFavorite.mockReturnValueOnce(
      new Promise<void>((r) => {
        release = r;
      }),
    );
    const tap = togglePhotoFavorite('a', false);
    const first = saveFavoriteSelection(['a', 'b'], false);
    const second = saveFavoriteSelection(['b', 'c'], true);
    const independent = saveFavoriteSelection(['d'], true);
    await independent;
    expect(mockSetAssetsFavorite.mock.calls.map(([ids]) => ids)).toEqual([['d']]);
    release();
    await Promise.all([tap, first, second]);
    expect(mockSetAssetsFavorite.mock.calls.map(([ids]) => ids)).toEqual([
      ['d'],
      ['a', 'b'],
      ['b', 'c'],
    ]);
  });

  it('does not start a queued selection or send updates after switching profiles', async () => {
    let release!: (result: { confirmed: string[] }) => void;
    mockSetAssetsFavorite.mockReturnValueOnce(
      new Promise((r) => {
        release = r;
      }),
    );
    const batches = vi.fn();
    const stopBatch = subscribeFavoriteBatches(batches);
    try {
      const first = saveFavoriteSelection(['a'], true);
      const second = saveFavoriteSelection(['a', 'b'], false);
      const next = togglePhotoFavorite('b', false);
      clearProfileMemory();
      release({ confirmed: ['a'] });
      await expect(second).rejects.toMatchObject({ name: 'AbortError' });
      await Promise.all([first, next]);
      expect(batches).not.toHaveBeenCalled();
      expect(mockSetAssetsFavorite).toHaveBeenCalledTimes(1);
      expect(mockSetAssetFavorite).not.toHaveBeenCalled();
    } finally {
      stopBatch();
    }
  });

  it('does not send queued taps or post confirmation after a profile switch', async () => {
    let finish!: () => void;
    mockSetAssetFavorite.mockReturnValueOnce(
      new Promise<void>((r) => {
        finish = r;
      }),
    );
    const listener = vi.fn();
    const stop = subscribeAssetPatches(listener);
    try {
      const saving = togglePhotoFavorite('a', false);
      void togglePhotoFavorite('a', true);
      clearProfileMemory();
      finish();
      await saving;
      expect(listener).toHaveBeenCalledTimes(2);
      expect(mockSetAssetFavorite).toHaveBeenCalledTimes(1);
      expect(pendingFavorite('a')).toBeUndefined();
    } finally {
      stop();
    }
  });

  it.each(['timeline', 'favorites'])(
    'puts back the final star when the grid has gone empty in %s',
    async (view) => {
      const single = { ...layout(1), titles: { '0': 'Solo' }, durations_ms: {}, flags: [1] };
      vi.stubGlobal('fetch', async (path: string) =>
        Response.json(
          path.startsWith('/api/assets/layout')
            ? single
            : path.startsWith('/api/assets?')
              ? { items: expand(timelineIndex(single)), next_cursor: null, total_count: 1 }
              : { years: [] },
        ),
      );
      useAppStore.setState({
        user: { ...admin, id: 'last-' + view },
        folders: [{ id: 'x', name: 'Test' }] as ReturnType<typeof useAppStore.getState>['folders'],
      });
      try {
        render(view === 'timeline' ? <TimelineView /> : <FavoritesView />);
        if (view === 'timeline') {
          await screen.findByRole('button', { name: 'Solo' });
          fireEvent.click(screen.getByRole('button', { name: 'Show only favorites' }));
        }
        const open = await screen.findByRole('button', { name: 'Solo' });
        fireEvent.click(open);
        act(() => publishAssetPatch('id-0', { is_favorite: false }));
        expect(screen.queryByRole('button', { name: 'Solo' })).toBeNull();
        act(() => publishAssetPatch('id-0', { is_favorite: true }));
        expect(await screen.findByRole('button', { name: 'Solo' })).toBeTruthy();
        act(() => useAppStore.getState().closeLightbox());
      } finally {
        vi.unstubAllGlobals();
      }
    },
  );

  it('keeps an edit made while a timeline refresh was in flight', async () => {
    let resolve!: (response: Response) => void;
    let count = 0;
    vi.stubGlobal('fetch', async (path: string) => {
      if (!path.startsWith('/api/assets/layout')) return Response.json({ years: [] });
      if (!count++) return Response.json(layout(4));
      return new Promise<Response>((r) => {
        resolve = r;
      });
    });
    useAppStore.setState({ user: { ...admin, id: 'pending-refresh' } });
    try {
      render(<TimelineView />);
      await screen.findByRole('button', { name: 'Beach' });
      act(() => useAppStore.getState().bumpLibraryRevision());
      await waitFor(() => expect(count).toBe(2));
      act(() => publishAssetPatch('id-3', { is_favorite: true, title: 'Lagoon' }));
      await act(async () => {
        resolve(Response.json(layout(4)));
      });
      const tile = screen.getByRole('button', { name: 'Lagoon' }).closest('.timeline-tile')!;
      expect(tile.querySelector('.tile-fav-btn')?.getAttribute('aria-pressed')).toBe('true');
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it('renders compact columns and gives the viewer the visible IDs', () => {
    const initial = timelineIndex(layout(5));
    const assets = change(initial, ['id-0', 'id-2'], 'trash');
    const { rerender } = render(<JustifiedTimeline assets={assets} />);
    const beach = screen.getByRole('button', { name: 'Beach' });
    expect(beach.tagName).toBe('BUTTON');
    expect(beach.querySelector('button')).toBeNull();
    expect(screen.getByRole('button', { name: 'photo 1' })).toBeTruthy();
    fireEvent.click(beach);
    expect(useAppStore.getState().lightboxAssetIds).toEqual(['id-1', 'id-3', 'id-4']);
    expect(useAppStore.getState().lightboxAssetId).toBe('id-3');
    act(() => useAppStore.getState().closeLightbox());
    const updated = change(assets, ['id-3'], { title: 'Ocean', is_favorite: true });
    rerender(<JustifiedTimeline assets={updated} />);
    expect(screen.queryByRole('button', { name: 'Beach' })).toBeNull();
    expect(
      screen
        .getByRole('button', { name: 'Ocean' })
        .closest('.timeline-tile')!
        .querySelector('.tile-fav-btn')
        ?.getAttribute('aria-pressed'),
    ).toBe('true');
  });

  it('shows a favourite set on a tile whose row is kept', () => {
    const assets = tiles();
    const { rerender } = render(<JustifiedTimeline assets={assets} />);
    const fav = () =>
      screen
        .getByRole('button', { name: 'Photo 2' })
        .closest('.timeline-tile')!
        .querySelector('.tile-fav-btn')!
        .getAttribute('aria-pressed');
    expect(fav()).toBe('false');
    const next = assets.slice();
    next[2] = { ...assets[2], is_favorite: true };
    rerender(<JustifiedTimeline assets={next} />);
    expect(fav()).toBe('true');
  });

  it('keeps a held photo selected through release and accepts the next real tap', () => {
    vi.useFakeTimers();
    try {
      render(<JustifiedTimeline assets={tiles()} />);
      const tile = screen.getByRole('button', { name: 'Photo 0' });
      const touches = [{ clientX: 30, clientY: 60 }];
      const hold = () => {
        fireEvent.touchStart(tile, { touches });
        act(() => vi.advanceTimersByTime(1600));
        fireEvent.touchEnd(tile, { touches: [] });
      };
      hold();
      fireEvent.click(tile, { detail: 1 });
      expect(screen.getByText('1 selected')).toBeTruthy();
      fireEvent.click(tile, { detail: 0 });
      expect(screen.queryByText('1 selected')).toBeNull();
      // Other browsers omit the synthesized click after holding a photo.
      hold();
      expect(screen.getByText('1 selected')).toBeTruthy();
      fireEvent.touchStart(tile, { touches });
      fireEvent.touchEnd(tile, { touches: [] });
      fireEvent.click(tile, { detail: 1 });
      expect(screen.queryByText('1 selected')).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it('cancels a tile hold when a stationary second finger lands outside that photo', () => {
    vi.useFakeTimers();
    try {
      render(<JustifiedTimeline assets={tiles()} />);
      const tile = screen.getByRole('button', { name: 'Photo 0' });
      const first = { clientX: 30, clientY: 60 };
      fireEvent.touchStart(tile, { touches: [first] });
      fireEvent.touchStart(document.body, { touches: [first, { clientX: 190, clientY: 60 }] });
      act(() => vi.advanceTimersByTime(750));
      expect(screen.queryByRole('region', { name: 'Bulk selection actions' })).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it('aborts a closed album picker, restores focus, and keeps the current selection on Escape', async () => {
    mockListAlbums.mockReturnValueOnce(new Promise(() => {}));
    render(<JustifiedTimeline assets={tiles()} />);
    fireEvent.click(screen.getAllByRole('button', { name: 'Select item' })[0]);
    const add = screen.getByRole('button', { name: 'Add to Album' });
    fireEvent.click(add);
    const [signal, writable] = mockListAlbums.mock.calls[0];
    expect(writable).toBe(true);
    expect(signal.aborted).toBe(false);
    expect(
      screen.getByRole('dialog', { name: 'Choose album' }).contains(document.activeElement),
    ).toBe(true);
    fireEvent.keyDown(document, { key: 'Escape' });
    expect(signal.aborted).toBe(true);
    expect(document.activeElement).toBe(add);
    expect(screen.queryByRole('dialog')).toBeNull();
    expect(screen.getByText('1 selected')).toBeTruthy();
    fireEvent.keyDown(document, { key: 'Escape' });
    expect(screen.queryByText('1 selected')).toBeNull();
  });

  it('retries unavailable albums, searches beyond the first page and preserves photos picked during a save', async () => {
    mockListAlbums.mockRejectedValueOnce(new Error('Offline')).mockResolvedValueOnce({
      items: Array.from({ length: 71 }, (_, i) => ({
        id: `a${i}`,
        title: `Trip ${i}`,
        asset_count: i,
      })),
    });
    let finish!: (result: { added_count: number }) => void;
    mockAddAlbumAssets.mockReturnValueOnce(
      new Promise((resolve) => {
        finish = resolve;
      }),
    );
    render(<JustifiedTimeline assets={tiles()} />);
    fireEvent.click(screen.getAllByRole('button', { name: 'Select item' })[0]);
    fireEvent.click(screen.getByRole('button', { name: 'Add to Album' }));
    expect((await screen.findByRole('alert')).textContent).toContain('Offline');
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    const search = await screen.findByRole('searchbox');
    expect(screen.queryByText('Trip 70')).toBeNull();
    expect(screen.getByText('Show more albums')).toBeTruthy();
    fireEvent.change(search, { target: { value: ' TRIP 70 ' } });
    fireEvent.click(screen.getByText('Trip 70'));
    expect(mockAddAlbumAssets).toHaveBeenCalledWith('a70', ['id-0']);
    expect(screen.queryByRole('dialog')).toBeNull();
    fireEvent.click(screen.getAllByRole('button', { name: 'Select item' })[0]);
    expect(screen.getByText('2 selected')).toBeTruthy();
    await act(async () => finish({ added_count: 1 }));
    expect(screen.getByText('1 selected')).toBeTruthy();
    expect(
      screen
        .getByRole('button', { name: 'Deselect item' })
        .closest('.timeline-tile')
        ?.querySelector('.tile-open')
        ?.getAttribute('aria-label'),
    ).toBe('Photo 1');
  });

  it('keeps only the unfinished album selection for retry after a partial write', async () => {
    const remove = vi
      .fn()
      .mockResolvedValueOnce({ removed_count: 1, processed: 2, failure: 'Offline.' })
      .mockResolvedValueOnce({ removed_count: 1, processed: 1 });
    render(<JustifiedTimeline assets={tiles()} onRemoveFromAlbum={remove} />);
    const buttons = screen.getAllByRole('button', { name: 'Select item' });
    for (const button of buttons.slice(0, 3)) fireEvent.click(button);
    const action = screen.getByRole('button', { name: 'Remove from Album' });
    await act(async () => {
      fireEvent.click(action);
    });
    expect(screen.getByText('1 selected')).toBeTruthy();
    await act(async () => {
      fireEvent.click(action);
    });
    expect(remove).toHaveBeenLastCalledWith(['id-2']);
    expect(screen.queryByText('1 selected')).toBeNull();
  });

  it('serializes album removals with other actions and leaves the selection ready for a retry', async () => {
    let reject!: (err: Error) => void;
    const remove = vi
      .fn()
      .mockReturnValueOnce(
        new Promise((_, r) => {
          reject = r;
        }),
      )
      .mockResolvedValueOnce({ removed_count: 1, processed: 1 });
    render(<JustifiedTimeline assets={tiles()} onRemoveFromAlbum={remove} />);
    fireEvent.click(screen.getAllByRole('button', { name: 'Select item' })[0]);
    const action = screen.getByRole('button', { name: 'Remove from Album' });
    fireEvent.click(action);
    fireEvent.click(action);
    expect(remove).toHaveBeenCalledTimes(1);
    expect(
      (screen.getByRole('button', { name: 'Add to Album' }) as HTMLButtonElement).disabled,
    ).toBe(true);
    await act(async () => reject(new Error('connection lost')));
    expect(screen.getByText('1 selected')).toBeTruthy();
    await act(async () => {
      fireEvent.click(action);
    });
    expect(remove).toHaveBeenCalledTimes(2);
    expect(screen.queryByText('1 selected')).toBeNull();
  });

  it('favourites a selection with one update', async () => {
    const onAssetUpdated = vi.fn();
    const onAssetsUpdated = vi.fn();
    render(
      <JustifiedTimeline
        assets={tiles()}
        onAssetUpdated={onAssetUpdated}
        onAssetsUpdated={onAssetsUpdated}
      />,
    );
    const selectButtons = screen.getAllByRole('button', { name: 'Select item' });
    fireEvent.click(selectButtons[0]);
    fireEvent.click(screen.getAllByRole('button', { name: 'Select item' })[0]);
    await act(async () => {
      const bar = screen.getByRole('region', { name: 'Bulk selection actions' });
      fireEvent.click(within(bar).getByRole('button', { name: /Favorite/ }));
    });
    await waitFor(() => expect(onAssetsUpdated).toHaveBeenCalledTimes(1));
    expect(onAssetsUpdated.mock.calls[0][0]).toHaveLength(2);
    expect(onAssetsUpdated.mock.calls[0][1]).toEqual({ is_favorite: true });
    expect(onAssetUpdated).not.toHaveBeenCalled();
    expect(mockSetAssetsFavorite).toHaveBeenCalledTimes(1);
    expect(mockSetAssetFavorite).not.toHaveBeenCalled();
  });

  it('offers removal in Favorites, updating just confirmed items and keeping the rest selected', async () => {
    const onAssetsUpdated = vi.fn();
    const assets = tiles().map((item) => ({ ...item, is_favorite: true }));
    mockSetAssetsFavorite.mockResolvedValueOnce({
      confirmed: ['id-0'],
      failure: 'Later batch failed.',
    });
    render(<JustifiedTimeline assets={assets} favoritesOnly onAssetsUpdated={onAssetsUpdated} />);
    for (const button of screen.getAllByRole('button', { name: 'Select item' }).slice(0, 2))
      fireEvent.click(button);
    const bar = screen.getByRole('region', { name: 'Bulk selection actions' });
    const remove = () => within(bar).getByRole('button', { name: 'Remove from Favorites' });
    fireEvent.click(remove());
    await within(bar).findByText('1 selected');
    expect(onAssetsUpdated).toHaveBeenCalledWith(['id-0'], { is_favorite: false });
    expect(mockSetAssetsFavorite).toHaveBeenCalledWith(
      ['id-0', 'id-1'],
      false,
      expect.any(Function),
    );
    fireEvent.click(remove());
    await waitFor(() =>
      expect(onAssetsUpdated).toHaveBeenLastCalledWith(['id-1'], { is_favorite: false }),
    );
    expect(screen.queryByRole('region', { name: 'Bulk selection actions' })).toBeNull();
  });

  it('takes trashed photos out without reloading the library', async () => {
    const onAssetsTrashed = vi.fn();
    render(
      <JustifiedTimeline assets={tiles()} stacksCollapsed onAssetsTrashed={onAssetsTrashed} />,
    );
    fireEvent.click(screen.getAllByRole('button', { name: 'Select item' })[0]);
    await act(async () => {
      const bar = screen.getByRole('region', { name: 'Bulk selection actions' });
      fireEvent.click(within(bar).getByRole('button', { name: /Move to Trash/ }));
    });
    await waitFor(() => expect(onAssetsTrashed).toHaveBeenCalledTimes(1));
    expect(useAppStore.getState().libraryRevision).toBe(0);
  });

  it('goes back to the top when the filter changes, not when the same list reloads', () => {
    const assets = tiles();
    const { container, rerender } = render(
      <div className="content-viewport">
        <JustifiedTimeline assets={assets} scrollResetKey="all" />
      </div>,
    );
    const scroller = container.querySelector('.content-viewport') as HTMLElement;
    scroller.scrollTop = 400;
    rerender(
      <div className="content-viewport">
        <JustifiedTimeline assets={assets.slice(1)} scrollResetKey="all" />
      </div>,
    );
    expect(scroller.scrollTop).toBeGreaterThan(0);
    rerender(
      <div className="content-viewport">
        <JustifiedTimeline assets={assets.slice(0, 2)} scrollResetKey="favorites" />
      </div>,
    );
    expect(scroller.scrollTop).toBe(0);
  });

  it('reloads when the grid cannot take trashed photos out', async () => {
    render(<JustifiedTimeline assets={tiles()} stacksCollapsed />);
    fireEvent.click(screen.getAllByRole('button', { name: 'Select item' })[0]);
    await act(async () => {
      const bar = screen.getByRole('region', { name: 'Bulk selection actions' });
      fireEvent.click(within(bar).getByRole('button', { name: /Move to Trash/ }));
    });
    await waitFor(() => expect(useAppStore.getState().libraryRevision).toBe(1));
  });
});
