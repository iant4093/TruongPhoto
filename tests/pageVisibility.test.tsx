// @vitest-environment jsdom
import { act, renderHook } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { useRuntime } from '../src/components/ResourceControls';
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
