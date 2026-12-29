// @vitest-environment jsdom
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { OnThisDay, DISMISS_KEY } from '../src/components/OnThisDay';
import { setDesktopHidden } from '../src/lib/pageVisibility';
import { setSetting } from '../src/lib/appSettings';
import { MemoriesView } from '../src/components/views/MemoriesView';
import { useAppStore } from '../src/store/useAppStore';

const trips = Array.from({ length: 42 }, (_, i) => ({
  title: `Trip ${i + 1}`,
  start_ms: 1000 + i,
  end_ms: 1000 + i,
  days: 1,
  total: 30,
  cover: { id: `cover-${i}` },
}));
const year = (y: number) => ({
  year: y,
  years: [2026, 2025, 2024],
  photos: y - 2000,
  videos: 0,
  months: [y - 2000, ...Array(11).fill(0)],
  trips: [],
  highlights: [],
  top_places: [],
  top_people: [],
  top_cameras: [],
});
const json = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } });
const failed = () => json({ error: { message: 'Try later' } }, 503);
const radio = (y: number) => screen.getByRole('radio', { name: String(y) });

afterEach(() => {
  vi.unstubAllGlobals();
  useAppStore.getState().resetForTest();
});

describe('Memories', () => {
  it('aborts stale year requests without reloading trips and ignores late responses', async () => {
    let resolveSlow!: (r: Response) => void;
    const slow = new Promise<Response>((resolve) => {
      resolveSlow = resolve;
    });
    const fetch = vi.fn((url: string, init: RequestInit) => {
      if (url.endsWith('/trips')) return Promise.resolve(json({ trips: [] }));
      if (url.endsWith('2025')) return slow;
      expect(init.signal).toBeTruthy();
      return Promise.resolve(json(year(url.endsWith('2024') ? 2024 : 2026)));
    });
    vi.stubGlobal('fetch', fetch);
    const { unmount } = render(<MemoriesView />);
    await screen.findByText('26');
    expect([radio(2026).tabIndex, radio(2025).tabIndex]).toEqual([0, -1]);
    fireEvent.keyDown(radio(2026), { key: 'ArrowRight' });
    expect(document.activeElement).toBe(radio(2025));
    expect(screen.queryByText('26')).toBeNull();
    expect(screen.getByText('Loading 2025…')).toBeTruthy();
    const pending = fetch.mock.calls.find(([url]) => url.endsWith('2025'))?.[1].signal;
    expect(pending?.aborted).toBe(false);
    fireEvent.keyDown(radio(2025), { key: 'End' });
    expect(pending?.aborted).toBe(true);
    await screen.findByText('24');
    await act(async () => {
      resolveSlow(json(year(2025)));
      await slow;
    });
    expect(radio(2024).getAttribute('aria-checked')).toBe('true');
    expect(screen.getByRole('img', { name: /January: 24/ })).toBeTruthy();
    expect(screen.queryByText('25')).toBeNull();
    expect(fetch.mock.calls.filter(([url]) => url.endsWith('/trips'))).toHaveLength(1);
    unmount();
    expect(fetch.mock.calls.every(([, init]) => init.signal?.aborted)).toBe(true);
  });

  it('keeps trips available during a failed review and retries only the failed section', async () => {
    let round = 0;
    let lists = 0;
    vi.stubGlobal('fetch', async (url: string) => {
      if (url.endsWith('/trips')) {
        lists++;
        return json({ trips: trips.slice(0, 1) });
      }
      return round++ === 0 ? failed() : json(year(2026));
    });
    render(<MemoriesView />);
    await screen.findByRole('alert');
    expect(screen.getByText('Trip 1')).toBeTruthy();
    expect(screen.queryByText('No memories yet')).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    await screen.findByText('2026 in review');
    expect(lists).toBe(1);
    expect(screen.queryByRole('alert')).toBeNull();
  });

  it('bounds trip rendering and restores focus and scroll after a failed trip and retry', async () => {
    let range = 0;
    let signal: AbortSignal | null | undefined;
    vi.stubGlobal('fetch', async (url: string, opts: RequestInit) => {
      if (url.endsWith('/trips')) return json({ trips });
      if (url.includes('/range?')) {
        signal = opts.signal;
        return range++ === 0 ? failed() : json({ items: [] });
      }
      return json(year(2026));
    });
    const { container } = render(
      <div className="content-viewport">
        <MemoriesView />
      </div>,
    );
    const viewport = container.querySelector('.content-viewport')!;
    await screen.findByText('Trip 1');
    expect(container.querySelectorAll('.trip-card')).toHaveLength(12);
    fireEvent.click(screen.getByRole('button', { name: /Show more trips/ }));
    expect(container.querySelectorAll('.trip-card')).toHaveLength(36);
    expect(document.activeElement).toBe(screen.getByText('Trip 13').closest('button'));
    viewport.scrollTop = 610;
    fireEvent.click(screen.getByText('Trip 13'));
    await screen.findByRole('alert');
    const back = screen.getByRole('button', { name: 'Back to Memories' });
    expect(document.activeElement).toBe(back);
    expect(viewport.scrollTop).toBe(0);
    expect(screen.queryByText('No photos left in this trip')).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    await screen.findByText('No photos left in this trip');
    fireEvent.click(back);
    expect(signal?.aborted).toBe(true);
    expect(viewport.scrollTop).toBe(610);
    expect(document.activeElement).toBe(screen.getByText('Trip 13').closest('button'));
    fireEvent.click(screen.getByRole('button', { name: 'Show fewer' }));
    expect(container.querySelectorAll('.trip-card')).toHaveLength(12);
  });

  it('keeps the review usable during a trip error and returns to the latest year if a year disappears', async () => {
    let reports = 0;
    let lists = 0;
    vi.stubGlobal('fetch', async (url: string) => {
      if (url.endsWith('/trips')) return lists++ === 0 ? failed() : json({ trips: [] });
      reports++;
      if (!url.endsWith('2025')) return json(year(2026));
      return reports === 2
        ? json(year(2025))
        : json({ ...year(2025), years: [2026, 2024], photos: 0 });
    });
    render(<MemoriesView />);
    await screen.findByRole('alert');
    fireEvent.click(radio(2025));
    await screen.findByText('25');
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    await waitFor(() => expect(screen.queryByRole('alert')).toBeNull());
    expect(reports).toBe(2);
    act(() => useAppStore.getState().bumpLibraryRevision());
    await screen.findByText('26');
    expect(radio(2026).getAttribute('aria-checked')).toBe('true');
    expect(lists).toBe(3);
  });
});

describe('On this day', () => {
  afterEach(() => {
    vi.useRealTimers();
    setDesktopHidden(false);
    setSetting(DISMISS_KEY, null);
  });

  it('cancels an unfinished read on hide and waits for the window to return', () => {
    const signals: AbortSignal[] = [];
    vi.stubGlobal('fetch', (_url: string, init: RequestInit) => {
      signals.push(init.signal!);
      return new Promise<Response>(() => {});
    });
    const { unmount } = render(<OnThisDay />);
    expect(signals).toHaveLength(1);
    act(() => setDesktopHidden(true));
    expect(signals[0].aborted).toBe(true);
    act(() => useAppStore.getState().bumpLibraryRevision());
    expect(signals).toHaveLength(1);
    act(() => setDesktopHidden(false));
    expect(signals).toHaveLength(2);
    unmount();
    expect(signals[1].aborted).toBe(true);
  });

  it('shows the next date after dismissal without restarting or reading in the tray', async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date(2026, 11, 31, 23, 59, 59));
    const requests: string[] = [];
    vi.stubGlobal('fetch', async (url: string) => {
      requests.push(url);
      return json({
        years: [
          { year: 2020, years_ago: requests.length + 5, total: 1, items: [{ id: 'sample' }] },
        ],
      });
    });
    let remove: () => void = () => {};
    await act(async () => {
      remove = render(<OnThisDay />).unmount;
    });
    fireEvent.click(screen.getByRole('button', { name: 'Hide On this day until tomorrow' }));
    expect(screen.queryByRole('region', { name: 'On this day' })).toBeNull();
    act(() => setDesktopHidden(true));
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000);
    });
    expect(requests).toHaveLength(1);
    await act(async () => setDesktopHidden(false));
    expect(requests[1]).toContain('year=2027&month=1&day=1');
    expect(screen.getByRole('button', { name: /7 years ago/ })).toBeTruthy();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(24 * 60 * 60 * 1000);
    });
    expect(requests[2]).toContain('year=2027&month=1&day=2');
    remove();
  });
});
