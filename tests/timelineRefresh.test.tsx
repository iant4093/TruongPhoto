// @vitest-environment jsdom
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { JustifiedTimeline } from '../src/components/JustifiedTimeline';
import {
  applyTimelinePlaceholders,
  layoutMatchesAssets,
  timelineLayoutToAssets,
} from '../src/lib/api';
import { sameLayoutGeometry } from '../src/lib/justifiedLayout';
import { useAppStore } from '../src/store/useAppStore';
import type { TimelineLayoutResponse, UserPublic } from '../src/types/api';

const mockSetAssetFavorite = vi.fn();
const mockTrashAssets = vi.fn();

vi.mock('../src/lib/api', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../src/lib/api')>();
  return {
    ...actual,
    setAssetFavorite: (...args: unknown[]) => mockSetAssetFavorite(...args),
    trashAssets: (...args: unknown[]) => mockTrashAssets(...args),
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

describe('timeline refresh', () => {
  it('recognises a refresh that changed nothing', () => {
    const l = layout(6);
    const shown = timelineLayoutToAssets({ ...l, placeholder_hashes: l.ids.map(() => 'h') });
    expect(layoutMatchesAssets(l, shown)).toBe(true);
    expect(layoutMatchesAssets({ ...l, flags: l.flags.map(() => 0) }, shown)).toBe(false);
    expect(layoutMatchesAssets({ ...l, titles: { '3': 'Lake' } }, shown)).toBe(false);
    expect(layoutMatchesAssets({ ...l, titles: {} }, shown)).toBe(false);
    expect(layoutMatchesAssets({ ...l, durations_ms: {} }, shown)).toBe(false);
    expect(layoutMatchesAssets({ ...l, thumb_versions: l.ids.map(() => 2) }, shown)).toBe(false);
    expect(layoutMatchesAssets(layout(5), shown)).toBe(false);
  });

  it('keeps known placeholders for the same thumbnail, also when photos shift', () => {
    const l = layout(6);
    const shown = timelineLayoutToAssets({
      ...l,
      placeholder_hashes: l.ids.map((id) => `h-${id}`),
    });
    // A new photo at the top shifts every tile; one thumbnail was regenerated.
    const next: TimelineLayoutResponse = {
      ...l,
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
    const assets = timelineLayoutToAssets(next, shown);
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

  it('applies loaded placeholders in one pass, by id when tiles moved', () => {
    const l = layout(3);
    const items = timelineLayoutToAssets(l);
    const hashes = ['a', 'b', 'c'];
    const shown = applyTimelinePlaceholders(items, l.ids, hashes);
    expect(shown.map((a) => a.placeholder_hash)).toEqual(hashes);
    expect(applyTimelinePlaceholders(shown, l.ids, hashes)).toBe(shown);
    const afterTrash = [items[0], items[2]];
    expect(
      applyTimelinePlaceholders(afterTrash, l.ids, hashes).map((a) => a.placeholder_hash),
    ).toEqual(['a', 'c']);
  });

  it('keeps the layout when only a favourite or title changes', () => {
    const items = timelineLayoutToAssets(layout(4));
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
    timelineLayoutToAssets(layout(3)).map((a, i) => ({ ...a, title: `Photo ${i}` }));

  it('shows a favourite set on a tile whose row is kept', () => {
    const assets = tiles();
    const { rerender } = render(<JustifiedTimeline assets={assets} />);
    const fav = () =>
      screen
        .getByRole('button', { name: 'Photo 2' })
        .querySelector('.tile-fav-btn')!
        .getAttribute('aria-pressed');
    expect(fav()).toBe('false');
    const next = assets.slice();
    next[2] = { ...assets[2], is_favorite: true };
    rerender(<JustifiedTimeline assets={next} />);
    expect(fav()).toBe('true');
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
