// @vitest-environment jsdom
import { act, renderHook } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { runtimeLabel, useRuntime } from '../src/components/ResourceControls';
import {
  observeVisibility,
  pageHidden,
  setDesktopHidden,
  trackDesktopVisibility,
} from '../src/lib/pageVisibility';

const desktop = vi.hoisted(() => ({
  events: new Map<string, () => void>(),
  visible: true,
}));
vi.mock('@tauri-apps/api/window', () => ({
  getCurrentWindow: () => ({
    isVisible: async () => desktop.visible,
    listen: async (name: string, handler: () => void) => {
      desktop.events.set(name, handler);
      return () => desktop.events.delete(name);
    },
  }),
}));

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  desktop.events.clear();
  desktop.visible = true;
  setDesktopHidden(false);
});

describe('Desktop and browser visibility', () => {
  it('coalesces browser and native events until both sources report visible', async () => {
    let hidden = false;
    vi.spyOn(document, 'hidden', 'get').mockImplementation(() => hidden);
    const changes: boolean[] = [];
    const stop = observeVisibility(() => changes.push(pageHidden()));
    const dispose = trackDesktopVisibility();
    try {
      await vi.waitFor(() => expect(desktop.events.size).toBe(2));
      desktop.events.get('main-window-hidden')!();
      window.dispatchEvent(new Event('tp-window-hidden'));
      hidden = true;
      document.dispatchEvent(new Event('visibilitychange'));
      desktop.events.get('main-window-shown')!();
      expect(changes).toEqual([true]);
      hidden = false;
      document.dispatchEvent(new Event('visibilitychange'));
      window.dispatchEvent(new Event('focus'));
      expect(changes).toEqual([true, false]);
    } finally {
      stop();
      dispose();
    }
    expect(desktop.events.size).toBe(0);
  });

  it('recovers from a stalled status body and ignores the old review when it finally resolves', async () => {
    vi.useFakeTimers();
    const advance = async (ms: number) =>
      act(async () => {
        await vi.advanceTimersByTimeAsync(ms);
      });
    const reads: AbortSignal[] = [];
    let finish!: (value: unknown) => void;
    const delayed = new Promise((resolve) => {
      finish = resolve;
    });
    vi.stubGlobal('fetch', async (_url: string, init: RequestInit) => {
      reads.push(init.signal!);
      if (reads.length === 2)
        return {
          ok: true,
          status: 200,
          headers: new Headers({ 'Content-Type': 'application/json' }),
          json: () => delayed,
        };
      return Response.json(
        reads.length === 1 ? { phase: 'ready', reviewing: true } : { phase: 'unloaded' },
      );
    });
    const active = () => 'review-1';
    const view = renderHook(() => useRuntime(true, false, active));
    try {
      await advance(0);
      expect(view.result.current?.reviewId).toBe('review-1');
      await advance(1500);
      expect(reads).toHaveLength(2);
      expect(reads[1].aborted).toBe(false);
      await advance(10_000);
      expect(reads[1].aborted).toBe(true);
      expect(runtimeLabel(view.result.current!)).toMatch(/unavailable/);
      expect(view.result.current?.reviewId).toBeUndefined();
      await advance(1500);
      expect(view.result.current?.stale).toBeFalsy();
      expect(view.result.current?.phase).toBe('unloaded');
      finish({ phase: 'ready', reviewing: true });
      await advance(0);
      expect(view.result.current?.phase).toBe('unloaded');
      expect(view.result.current?.reviewId).toBeUndefined();
      expect(reads).toHaveLength(3);
    } finally {
      view.unmount();
    }
    await advance(30_000);
    expect(reads).toHaveLength(3);
  });

  it('shows a missing first reading and never schedules a retry behind a hidden window', async () => {
    vi.useFakeTimers();
    const fetch = vi
      .fn()
      .mockRejectedValueOnce(new Error('offline'))
      .mockResolvedValueOnce(Response.json({ phase: 'basic' }));
    vi.stubGlobal('fetch', fetch);
    const view = renderHook(() => useRuntime());
    try {
      await act(async () => {
        await vi.advanceTimersByTimeAsync(0);
      });
      expect(view.result.current).toBeNull();
      act(() => setDesktopHidden(true));
      await act(async () => {
        await vi.advanceTimersByTimeAsync(60_000);
      });
      expect(fetch).toHaveBeenCalledTimes(1);
      await act(async () => setDesktopHidden(false));
      expect(fetch).toHaveBeenCalledTimes(2);
      expect(view.result.current?.phase).toBe('basic');
    } finally {
      view.unmount();
    }
  });

  it('aborts an outstanding status read, stays quiet in the tray and resumes once', async () => {
    const reads: AbortSignal[] = [];
    vi.stubGlobal(
      'fetch',
      vi.fn((_input: RequestInfo | URL, init?: RequestInit) => {
        const signal = init!.signal!;
        reads.push(signal);
        return new Promise<Response>((_resolve, reject) => {
          signal.addEventListener(
            'abort',
            () => reject(new DOMException('aborted', 'AbortError')),
            { once: true },
          );
        });
      }),
    );
    const view = renderHook(() => useRuntime());
    expect(reads).toHaveLength(1);
    await act(async () => {
      setDesktopHidden(true);
      window.dispatchEvent(new Event('tp-runtime-change'));
    });
    expect(reads[0].aborted).toBe(true);
    expect(reads).toHaveLength(1);
    await act(async () => {
      setDesktopHidden(false);
      setDesktopHidden(false);
    });
    expect(reads).toHaveLength(2);
    view.unmount();
    expect(reads[1].aborted).toBe(true);
  });
});
