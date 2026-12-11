import { describe, expect, it } from 'vitest';
import {
  assetsTrashedRevision,
  noteAssetsTrashed,
  observeAssetsTrashed,
  patchFavoritesList,
  publishAssetsTrashed,
  subscribeAssetsTrashed,
  type DroppedFavorite,
} from '../src/lib/assetPatches';
import { patchAffectsSearch } from '../src/components/SearchResultsView';
import { dropTrashedFromYears } from '../src/components/OnThisDay';
import type { AssetSummary } from '../src/types/api';

const asset = (id: string): AssetSummary =>
  ({ id, is_favorite: true, title: null }) as unknown as AssetSummary;

describe('patchFavoritesList', () => {
  it('drops an unfavourited photo and puts it back in place when favourited again', () => {
    const dropped = new Map<string, DroppedFavorite>();
    const items = [asset('a'), asset('b'), asset('c')];

    const removed = patchFavoritesList(items, dropped, 'b', { is_favorite: false });
    if (removed === 'reload') throw new Error('unexpected reload');
    expect(removed.items.map((a) => a.id)).toEqual(['a', 'c']);
    expect(removed.countDelta).toBe(-1);

    const back = patchFavoritesList(removed.items, dropped, 'b', { is_favorite: true });
    if (back === 'reload') throw new Error('unexpected reload');
    expect(back.items.map((a) => a.id)).toEqual(['a', 'b', 'c']);
    expect(back.items[1].is_favorite).toBe(true);
    expect(back.countDelta).toBe(1);
  });

  it('asks for a reload for a new favourite it never listed', () => {
    expect(patchFavoritesList([asset('a')], new Map(), 'z', { is_favorite: true })).toBe('reload');
    const same = [asset('a')];
    expect(patchFavoritesList(same, new Map(), 'z', { title: 'x' })).toEqual({
      items: same,
      countDelta: 0,
    });
  });
});

describe('patchAffectsSearch', () => {
  it('re-runs only when the edit can change what matches', () => {
    expect(patchAffectsSearch({ favorite: true }, { is_favorite: false })).toBe(true);
    expect(patchAffectsSearch({}, { is_favorite: false })).toBe(false);
    expect(patchAffectsSearch({ geo_query: 'Paris' }, { geo_city: 'Lyon' })).toBe(true);
    expect(patchAffectsSearch({ query: 'beach' }, { title: 'Beach day' })).toBe(true);
    expect(patchAffectsSearch({ query: '  ' }, { title: 'Beach day' })).toBe(false);
  });
});

describe('publishAssetsTrashed', () => {
  it('reports whether the grid the viewer was opened from took the photos out', () => {
    expect(publishAssetsTrashed(['a'])).toBe(false);
    const seen: string[][] = [];
    const offOther = subscribeAssetsTrashed((ids) => {
      seen.push(ids);
      return false;
    });
    expect(publishAssetsTrashed(['a'])).toBe(false);
    const offOwner = subscribeAssetsTrashed(() => true);
    expect(publishAssetsTrashed(['b'])).toBe(true);
    expect(seen).toEqual([['a'], ['b']]);
    offOwner();
    offOther();
    expect(publishAssetsTrashed(['c'])).toBe(false);
  });
});

describe('photos trashed in place', () => {
  it('reach the lists outside the grids from a grid and from the viewer', () => {
    const heard: string[][] = [];
    const before = assetsTrashedRevision();
    const stop = observeAssetsTrashed((ids) => heard.push(ids));
    noteAssetsTrashed(['a']);
    publishAssetsTrashed(['b']);
    stop();
    noteAssetsTrashed(['c']);
    expect(heard).toEqual([['a'], ['b']]);
    expect(assetsTrashedRevision()).toBe(before + 3);
  });

  it('leave On This Day, and a year left empty goes', () => {
    const years = [
      { year: 2024, years_ago: 1, total: 2, items: [asset('a'), asset('b')] },
      { year: 2023, years_ago: 2, total: 1, items: [asset('c')] },
    ];
    expect(dropTrashedFromYears(years, ['x'])).toBe(years);
    const next = dropTrashedFromYears(years, ['a', 'c']);
    expect(next).toEqual([{ year: 2024, years_ago: 1, total: 1, items: [asset('b')] }]);
  });
});
