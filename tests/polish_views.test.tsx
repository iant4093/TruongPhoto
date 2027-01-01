// @vitest-environment jsdom
import { act, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { PhotoMenuHost } from '../src/components/PhotoMenu';
import { InspectorDrawer } from '../src/components/InspectorDrawer';
import { Lightbox } from '../src/components/Lightbox';
import { SlideshowHost, playSlideshow, useSlideshow } from '../src/components/Slideshow';
import { ChatView } from '../src/components/views/ChatView';
import { useAppStore } from '../src/store/useAppStore';
import type { AssetDetail, ChatMessageView, SendChatMessageResponse } from '../src/types/api';

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  });
}

describe('Polished Native UX Features', () => {
  beforeEach(() => {
    useAppStore.getState().resetForTest();
  });

  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it('shows optimistic user message and animated thinking indicator immediately in ChatView', async () => {
    let resolveMessage!: (resp: Response) => void;
    const messagePromise = new Promise<Response>((resolve) => {
      resolveMessage = resolve;
    });

    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        const method = init?.method ?? 'GET';
        if (url === '/api/chat/sessions' && method === 'GET') return jsonResponse({ items: [] });
        if (url === '/api/chat/runtime?compact=true') {
          return jsonResponse({ phase: 'unloaded', active_chat_tier: 'tier2', busy: false });
        }
        if (url === '/api/admin/ai/models')
          return jsonResponse({ error: { code: 'FORBIDDEN', message: 'nope' } }, 403);
        if (url === '/api/chat/sessions' && method === 'POST') {
          return jsonResponse({
            session: {
              id: 's-opt',
              title: 'show me sunsets',
              created_at_ms: 1000,
              updated_at_ms: 1000,
              message_count: 0,
            },
          });
        }
        if (url === '/api/chat/sessions/s-opt/messages' && method === 'POST') {
          return messagePromise;
        }
        throw new Error(`Unexpected fetch: ${method} ${url}`);
      }),
    );

    render(<ChatView />);

    const textarea = await screen.findByLabelText('Ask AI prompt');
    fireEvent.change(textarea, { target: { value: 'show me sunsets' } });

    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Send' }));
    });

    // User's prompt and thinking indicator appear IMMEDIATELY before backend responds
    const userBubble = document.querySelector('.chat-bubble.is-user');
    expect(userBubble?.textContent).toBe('show me sunsets');
    expect(screen.getByRole('status', { name: 'Reply progress' }).textContent).toMatch(
      /processing|searching/i,
    );
    expect(screen.getByRole('status', { name: 'AI resources' }).textContent).toContain(
      'Model loads when needed',
    );

    const userMsg: ChatMessageView = {
      id: 'm-user',
      session_id: 's-opt',
      role: 'user',
      content: 'show me sunsets',
      plan: null,
      hits: [],
      reranked: false,
      planner_mode: null,
      elapsed_ms: null,
      created_at_ms: 1001,
    };
    const assistantMsg: ChatMessageView = {
      id: 'm-asst',
      session_id: 's-opt',
      role: 'assistant',
      content: 'Here are your sunset photos!',
      plan: null,
      hits: [],
      reranked: false,
      planner_mode: 'exact_simd',
      elapsed_ms: 850,
      created_at_ms: 1002,
    };
    const payload: SendChatMessageResponse = {
      user_message: userMsg,
      assistant_message: assistantMsg,
      active_filters: {
        semantic_query: 'sunset',
        tags: [],
        person_names: [],
        location_query: null,
        camera_model: null,
        kind: null,
        favorite: null,
        date_from_ms: null,
        date_to_ms: null,
        ocr_terms: null,
        clear_prior_filters: false,
        assistant_reply: 'Here are your sunset photos!',
        follow_up_suggestions: [],
      },
      hits: [],
      total_count: 0,
      planner_mode: 'exact_simd',
      reranked: false,
      elapsed_ms: 850,
    };

    await act(async () => {
      resolveMessage(jsonResponse(payload));
    });

    expect(await screen.findByText('Here are your sunset photos!')).toBeTruthy();
    expect(useAppStore.getState().chatSending).toBe(false);
  });

  it.each([0, 1309])(
    'preserves the position reached while loading history with %i pixels of native scroll correction',
    async (nativeCorrection) => {
      let respond!: (response: Response) => void;
      const older = new Promise<Response>((resolve) => {
        respond = resolve;
      });
      vi.stubGlobal(
        'fetch',
        vi.fn(async (input: RequestInfo | URL) =>
          String(input).startsWith('/api/chat/sessions/history?')
            ? older
            : jsonResponse({ items: [] }),
        ),
      );
      const current: ChatMessageView = {
        id: 'm2',
        session_id: 'history',
        role: 'user',
        content: 'Where I was reading',
        plan: null,
        hits: [],
        reranked: false,
        planner_mode: null,
        elapsed_ms: null,
        created_at_ms: 2,
      };
      useAppStore.setState({
        activeChatSessionId: 'history',
        chatMessages: [current],
        chatHasOlder: true,
      });
      const { container } = render(<ChatView />);
      const stream = container.querySelector('.chat-stream-scroll')!;
      const row = (await screen.findByText(current.content)).closest('.chat-bubble-row')!;
      // Model a tall photo grid inserted above the current message. The
      // browser may already have adjusted its scroll position before React
      // measures the old row, or it may leave the adjustment to the app.
      vi.spyOn(row, 'getBoundingClientRect').mockImplementation(() => {
        const gridHeight = useAppStore.getState().chatMessages.length > 1 ? 1309 : 0;
        return new DOMRect(0, 142 + gridHeight - stream.scrollTop, 560, 48);
      });
      fireEvent.click(screen.getByRole('button', { name: 'Earlier messages' }));
      stream.scrollTop = 500;
      fireEvent.scroll(stream);
      const readingTop = row.getBoundingClientRect().top;
      stream.scrollTop += nativeCorrection;
      await act(async () => {
        respond(
          jsonResponse({
            messages: [
              { ...current, id: 'm1', content: 'Earlier photo results', created_at_ms: 1 },
            ],
            has_older: false,
          }),
        );
      });
      expect(await screen.findByText('Earlier photo results')).toBeTruthy();
      expect(row.isConnected).toBe(true);
      expect(row.getBoundingClientRect().top).toBe(readingTop);
      expect(stream.scrollTop).toBe(1809);
    },
  );

  it('keeps the last reply in view as a draft grows without moving a reader up the thread', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => jsonResponse({ items: [] })),
    );
    const disconnect = vi.fn();
    let resize!: () => void;
    vi.stubGlobal(
      'ResizeObserver',
      class {
        constructor(private onResize: () => void) {}
        observe(el: Element) {
          if (el.matches('.chat-stream-scroll')) resize = this.onResize;
        }
        disconnect = disconnect;
      },
    );
    const available = vi.spyOn(Element.prototype, 'clientHeight', 'get').mockReturnValue(500);
    vi.spyOn(Element.prototype, 'scrollHeight', 'get').mockReturnValue(1300);
    const { container, unmount } = render(<ChatView />);
    await screen.findByLabelText('Ask AI prompt');
    const stream = container.querySelector('.chat-stream-scroll')!;
    available.mockReturnValue(400);
    resize();
    expect(stream.scrollTop).toBe(0);
    await act(async () => {
      useAppStore.setState({
        activeChatSessionId: 'history',
        chatMessages: [
          {
            id: 'last',
            session_id: 'history',
            role: 'assistant',
            content: 'Latest reply',
            plan: null,
            hits: [],
            reranked: false,
            planner_mode: null,
            elapsed_ms: null,
            created_at_ms: 1,
          },
        ],
      });
    });
    stream.scrollTop = 899.5;
    available.mockReturnValue(290);
    resize();
    expect(stream.scrollTop).toBe(1300);
    // A small intentional scroll up is inside the normal follow distance.
    stream.scrollTop = 975;
    fireEvent.scroll(stream);
    available.mockReturnValue(240);
    resize();
    expect(stream.scrollTop).toBe(975);
    unmount();
    expect(disconnect).toHaveBeenCalled();
  });

  it.each([false, true])(
    'keeps the right position when late model status arrives, scrolled up = %s',
    async (reading) => {
      let reply!: (response: Response) => void;
      const status = new Promise<Response>((resolve) => {
        reply = resolve;
      });
      vi.stubGlobal(
        'fetch',
        vi.fn(async (input: RequestInfo | URL) =>
          String(input).startsWith('/api/chat/runtime?') ? status : jsonResponse({ items: [] }),
        ),
      );
      const height = vi.spyOn(Element.prototype, 'scrollHeight', 'get').mockReturnValue(1200);
      const { container } = render(<ChatView />);
      await screen.findByLabelText('Ask AI prompt');
      const stream = container.querySelector('.chat-stream-scroll')!;
      expect(stream.scrollTop).toBe(0);
      await act(async () => {
        useAppStore.setState({
          activeChatSessionId: 'history',
          chatMessages: [
            {
              id: 'm1',
              session_id: 'history',
              role: 'user',
              content: 'summer',
              plan: null,
              hits: [],
              reranked: false,
              planner_mode: null,
              elapsed_ms: null,
              created_at_ms: 1,
            },
          ],
        });
      });
      expect(stream.scrollTop).toBe(1200);
      if (reading) {
        stream.scrollTop = 200;
        fireEvent.scroll(stream);
      }
      height.mockReturnValue(1235);
      await act(async () => {
        reply(jsonResponse({ phase: 'unloaded' }));
      });
      expect(await screen.findByText('Model loads when needed')).toBeTruthy();
      expect(stream.scrollTop).toBe(reading ? 200 : 1235);
      await act(async () => {
        useAppStore.setState({ activeChatSessionId: null, chatMessages: [] });
      });
      expect(stream.scrollTop).toBe(0);
    },
  );

  it('follows new replies without animation when reduced motion is requested', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => jsonResponse({ items: [] })),
    );
    const { container } = render(<ChatView />);
    await screen.findByLabelText('Ask AI prompt');
    const tail = container.querySelector('.chat-stream-inner')!.lastElementChild!;
    const follow = vi.fn();
    tail.scrollIntoView = follow;
    vi.stubGlobal(
      'matchMedia',
      vi.fn((media: string) => ({
        matches: media === '(prefers-reduced-motion: reduce)',
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
      })),
    );
    await act(async () => {
      useAppStore.setState({ chatSending: true, chatPendingStartedAt: Date.now() });
    });
    expect(follow).toHaveBeenCalledWith({ behavior: 'auto', block: 'end' });
    await act(async () => {
      useAppStore.setState({ chatSending: false, chatPendingStartedAt: null });
    });
  });

  it('opens and revisits Ask AI without warming a model and releases it when hidden or left', async () => {
    const calls: string[] = [];
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        const method = init?.method ?? 'GET';
        calls.push(`${method} ${url}`);
        if (url === '/api/chat/sessions') return jsonResponse({ items: [] });
        if (url === '/api/chat/runtime?compact=true') {
          return jsonResponse({ phase: 'unloaded', active_chat_tier: 'tier2', busy: false });
        }
        if (url === '/api/chat/release') return new Response(null, { status: 204 });
        return jsonResponse({ error: { code: 'FORBIDDEN', message: 'nope' } }, 403);
      }),
    );
    const hidden = { value: 'visible' as DocumentVisibilityState };
    vi.spyOn(document, 'visibilityState', 'get').mockImplementation(() => hidden.value);

    const { unmount } = render(<ChatView />);
    await screen.findByLabelText('Ask AI prompt');
    expect(calls).not.toContain('POST /api/chat/warmup');

    hidden.value = 'hidden';
    await act(async () => {
      document.dispatchEvent(new Event('visibilitychange'));
    });
    expect(calls).toContain('POST /api/chat/release');

    hidden.value = 'visible';
    await act(async () => {
      document.dispatchEvent(new Event('visibilitychange'));
    });
    expect(calls).not.toContain('POST /api/chat/warmup');

    await act(async () => {
      unmount();
    });
    expect(calls.filter((c) => c === 'POST /api/chat/release')).toHaveLength(2);
  });

  it('toggles Lightbox zoom on direct photo click', async () => {
    const detail: AssetDetail = {
      summary: {
        id: 'asset-zoom',
        folder_id: 'f-1',
        kind: 'photo',
        capture_at_ms: 1_700_000_000_000,
        width: 4000,
        height: 3000,
        duration_ms: null,
        aspect_ratio: 4 / 3,
        is_favorite: false,
        deleted_at_ms: null,
        thumb_rel_path: 'aa/bb.webp',
        thumb_ready: true,
        title: 'Zoomable Photo',
        rating: null,
        gps_lat: null,
        gps_lon: null,
        geo_city: null,
        geo_country: null,
        camera_model: 'Canon EOS R7',
      },
      files: [],
      photo_meta: null,
      video_meta: null,
      overrides: null,
      tags: [],
      histogram: null,
      album_ids: [],
      playback: {
        mode: 'image',
        direct_url: null,
        hls_url: null,
        live_video_url: null,
        has_raw: false,
        preview_url: '/api/media/asset-zoom/preview',
        thumb_url: '/api/media/asset-zoom/thumb',
        original_url: '/api/media/asset-zoom/original',
      },
    };

    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        if (String(input) === '/api/assets/asset-zoom') return jsonResponse(detail);
        throw new Error(`Unexpected fetch: ${String(input)}`);
      }),
    );

    useAppStore.setState({
      authenticated: true,
      lightboxAssetId: 'asset-zoom',
      lightboxAssetIds: ['asset-zoom'],
    });

    render(<Lightbox />);

    const img = await screen.findByAltText('Zoomable Photo');
    expect(screen.getByText('Fit')).toBeTruthy();

    fireEvent.click(img);
    expect(screen.getByText('2.3×')).toBeTruthy();

    fireEvent.click(img);
    expect(screen.getByText('Fit')).toBeTruthy();
  });

  it('opens custom right-click ContextMenu instead of default browser menu', async () => {
    useAppStore.setState({
      authenticated: true,
      user: {
        id: 'u-1',
        username: 'ian',
        display_name: 'Ian',
        role: 'admin',
        avatar_color: '#4a4a4a',
      },
    });

    render(
      <div>
        <PhotoMenuHost />
        <div data-testid="canvas-surface">Surface</div>
      </div>,
    );

    const surface = screen.getByTestId('canvas-surface');
    fireEvent.contextMenu(surface, { clientX: 120, clientY: 160 });

    expect(await screen.findByRole('menu', { name: 'Context actions' })).toBeTruthy();
    expect(screen.getByRole('menuitem', { name: /Ask AI Assistant/i })).toBeTruthy();
    expect(screen.getByRole('menuitem', { name: /Open Settings/i })).toBeTruthy();
  });

  it('mounts the status dialog only when needed and returns focus after rapid reopen', () => {
    vi.useFakeTimers();
    const { refreshSystemInfo } = useAppStore.getState();
    try {
      const refresh = vi.fn(async () => {});
      useAppStore.setState({ refreshSystemInfo: refresh });
      const close = vi.fn();
      const panel = (open: boolean) => (
        <>
          <button type="button">Show status</button>
          <InspectorDrawer open={open} onClose={close} />
        </>
      );
      const { container, rerender } = render(panel(false));
      const opener = screen.getByText('Show status');
      opener.focus();
      expect(container.querySelector('.inspector-drawer')).toBeNull();
      expect(refresh).not.toHaveBeenCalled();

      rerender(panel(true));
      const closeButton = screen.getByLabelText('Close panel');
      expect(document.activeElement).toBe(closeButton);
      fireEvent.keyDown(closeButton, { key: 'Tab' });
      expect(document.activeElement).toBe(screen.getByLabelText('Refresh server status'));
      fireEvent.keyDown(document.activeElement!, { key: 'Tab', shiftKey: true });
      expect(document.activeElement).toBe(closeButton);
      fireEvent.keyDown(closeButton, { key: 'Escape' });
      expect(close).toHaveBeenCalledTimes(1);
      rerender(panel(false));
      expect(document.activeElement).toBe(opener);

      rerender(panel(true));
      act(() => {
        vi.advanceTimersByTime(500);
      });
      expect(screen.getByRole('dialog')).toBeTruthy();
      expect(document.activeElement).toBe(screen.getByLabelText('Close panel'));
      rerender(panel(false));
      act(() => {
        vi.advanceTimersByTime(500);
      });
      expect(container.querySelector('.inspector-drawer')).toBeNull();
      expect(refresh).toHaveBeenCalledTimes(2);
      expect(document.activeElement).toBe(opener);
    } finally {
      useAppStore.setState({ refreshSystemInfo });
      vi.useRealTimers();
    }
  });

  it('does not fetch host or queue information while viewing photo details', async () => {
    const requests: string[] = [];
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        requests.push(String(input));
        return jsonResponse({ error: { code: 'NOT_FOUND', message: 'Unavailable' } }, 404);
      }),
    );
    useAppStore.setState({
      selectedAssetId: 'missing-139',
      user: {
        id: 'u-1',
        username: 'admin',
        display_name: 'Admin',
        role: 'admin',
        avatar_color: '#222222',
      },
    });
    render(<InspectorDrawer open={true} onClose={() => {}} />);
    expect(screen.getByRole('dialog', { name: 'Photo details' })).toBeTruthy();
    await act(async () => {});
    expect(requests.some((url) => url.includes('missing-139'))).toBe(true);
    expect(requests).not.toContain('/api/system/info?compact=true');
    expect(requests).not.toContain('/api/admin/ai/models');
  });

  it('defaults InspectorDrawer to Server Status when not in a photo and clears selection on Lightbox close', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input);
        if (url === '/api/system/info?compact=true') {
          return jsonResponse({
            version: '0.1.0',
            platform: 'macos',
            arch: 'aarch64',
            hostname: 'ian-mac',
            bind_host: '127.0.0.1',
            port: 38420,
            mdns_enabled: true,
            mdns_active: true,
            mdns_url: 'http://truongphoto.local:38420',
            lan_urls: ['http://192.168.1.10:38420'],
            tailscale_url: null,
            desktop_pin_lock: false,
            hardware: {
              total_ram_bytes: 36 * 1024 ** 3,
              cpu_cores: 14,
              recommended_vision_tier: 'tier3',
              recommended_chat_tier: 'tier3',
            },
            power: {
              sleeping: false,
              display_asleep: false,
              session_locked: false,
              on_battery: false,
            },
            throttle: null,
            stats: { asset_count: 453, folder_count: 1, db_size_bytes: 12_000_000 },
          });
        }
        if (url === '/api/admin/ai/models') {
          return jsonResponse({ error: { code: 'FORBIDDEN', message: 'skip' } }, 403);
        }
        throw new Error(`Unexpected fetch: ${url}`);
      }),
    );

    useAppStore.getState().openLightbox('a-1', ['a-1']);
    expect(useAppStore.getState().selectedAssetId).toBe('a-1');
    useAppStore.getState().closeLightbox();
    expect(useAppStore.getState().selectedAssetId).toBeNull();

    useAppStore.setState({
      authenticated: true,
      wsConnected: true,
      user: {
        id: 'u-1',
        username: 'ian',
        display_name: 'Ian',
        role: 'viewer',
        avatar_color: '#4a4a4a',
      },
    });

    render(<InspectorDrawer open={true} onClose={() => {}} />);

    expect(await screen.findByRole('heading', { name: 'Server Status', level: 2 })).toBeTruthy();
    expect(screen.getByRole('heading', { name: /Watched Folders/, level: 3 })).toBeTruthy();
    expect(await screen.findByText('ian-mac')).toBeTruthy();
    expect(screen.getByText('Folders')).toBeTruthy();
    for (const label of ['Database', 'AI & Activity', 'Resources', 'Network Access']) {
      expect(screen.queryByText(label)).toBeNull();
    }
    expect(screen.getByText('Online')).toBeTruthy();
  });
});

describe('Slideshow', () => {
  afterEach(() => {
    act(() => useSlideshow.getState().stop());
    vi.useRealTimers();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  function controlledSlides() {
    const images: Frame[] = [];
    class Frame {
      onload: (() => void) | null = null;
      onerror: (() => void) | null = null;
      src = '';
      removeAttribute = vi.fn();
      constructor() {
        images.push(this);
      }
    }
    vi.stubGlobal('Image', Frame);
    return images;
  }

  it('offers close and recovery without playback controls for a single photo', () => {
    const images = controlledSlides();
    render(<SlideshowHost />);
    act(() => playSlideshow(['a'], 'Trip'));
    const dialog = screen.getByRole('dialog');
    expect(screen.queryByLabelText('Previous photo')).toBeNull();
    expect(screen.queryByLabelText('Next photo')).toBeNull();
    expect(screen.queryByLabelText('Pause slideshow')).toBeNull();
    act(() => images[0].onerror?.());
    fireEvent.keyDown(dialog, { key: 'ArrowRight' });
    expect(images).toHaveLength(1);
    fireEvent.click(screen.getByText('Retry photo'));
    expect(images).toHaveLength(2);
    fireEvent.click(screen.getByLabelText('Close slideshow'));
    expect(screen.queryByRole('dialog')).toBeNull();
  });

  it('retains the keyboard in the show and restores focus when it closes', () => {
    controlledSlides();
    render(
      <>
        <button>Opener</button>
        <SlideshowHost />
      </>,
    );
    const opener = screen.getByText('Opener');
    opener.focus();
    act(() => playSlideshow(['a', 'b'], 'Trip'));
    const dialog = screen.getByRole('dialog');
    expect(document.activeElement).toBe(dialog);
    fireEvent.keyDown(dialog, { key: 'Tab', shiftKey: true });
    expect(document.activeElement).toBe(screen.getByLabelText('Close slideshow'));
    fireEvent.keyDown(document.activeElement!, { key: 'Tab' });
    expect(document.activeElement).toBe(screen.getByLabelText('Previous photo'));
    fireEvent.keyDown(document.activeElement!, { key: 'Escape' });
    expect(screen.queryByRole('dialog')).toBeNull();
    expect(document.activeElement).toBe(opener);
  });

  it('cancels stalled previews, ignores late completions and supports a manual retry', () => {
    vi.useFakeTimers();
    const images = controlledSlides();
    render(<SlideshowHost />);
    act(() => playSlideshow(['a', 'b', 'c'], 'Trip'));
    expect(images).toHaveLength(1);
    const old = images[0].onload;
    act(() => vi.advanceTimersByTime(15000));
    expect(screen.getByRole('status').textContent).toContain('Couldn’t load');
    expect(images[0].removeAttribute).toHaveBeenCalledWith('src');
    fireEvent.click(screen.getByText('Retry photo'));
    act(() => old?.());
    expect(document.querySelector('.slideshow-image')).toBeNull();
    expect(images).toHaveLength(2);
    act(() => images[1].onload?.());
    expect(document.querySelector('.slideshow-image')?.getAttribute('src')).toBe(images[1].src);
    expect(images).toHaveLength(3);
    fireEvent.click(screen.getByLabelText('Pause slideshow'));
    expect(images[2].removeAttribute).toHaveBeenCalledWith('src');
    fireEvent.click(screen.getByLabelText('Next photo'));
    act(() => images[3].onload?.());
    const previous = document.querySelector('.is-leaving')!;
    expect(previous).toBeTruthy();
    fireEvent.animationEnd(previous);
    expect(document.querySelector('.is-leaving')).toBeNull();
    expect(images).toHaveLength(4);
  });

  it('waits while hidden and pauses after failed slides instead of polling a disconnected album', () => {
    vi.useFakeTimers();
    const images = controlledSlides();
    let hidden = true;
    vi.spyOn(document, 'hidden', 'get').mockImplementation(() => hidden);
    render(<SlideshowHost />);
    act(() => playSlideshow(['a', 'b', 'c', 'd', 'e'], 'Trip'));
    expect(images).toHaveLength(0);
    hidden = false;
    fireEvent(document, new Event('visibilitychange'));
    for (let i = 0; i < 3; i++) {
      act(() => images[i].onerror?.());
      act(() => vi.advanceTimersByTime(2500));
    }
    expect(screen.getByLabelText('Play slideshow')).toBeTruthy();
    expect(screen.getByRole('status').textContent).toContain('paused');
    act(() => vi.advanceTimersByTime(60000));
    expect(images).toHaveLength(3);
    fireEvent.click(screen.getByLabelText('Next photo'));
    hidden = true;
    fireEvent(document, new Event('visibilitychange'));
    expect(images[3].removeAttribute).toHaveBeenCalledWith('src');
    expect(document.querySelector('.slideshow-image')).toBeNull();
  });

  it('holds while the window is hidden and carries on when it is shown', async () => {
    vi.useFakeTimers();
    // Every photo "loads" at once.
    class LoadedImage {
      onload: (() => void) | null = null;
      onerror: (() => void) | null = null;
      decoding = '';
      set src(_url: string) {
        queueMicrotask(() => this.onload?.());
      }
    }
    vi.stubGlobal('Image', LoadedImage);
    let hidden = false;
    vi.spyOn(document, 'hidden', 'get').mockImplementation(() => hidden);
    render(<SlideshowHost />);
    await act(async () => {
      playSlideshow(['a', 'b', 'c'], 'Trip');
      await Promise.resolve();
    });
    expect(document.querySelector('.slideshow-title')?.textContent).toBe('Trip · 1 / 3');

    hidden = true;
    await act(async () => {
      document.dispatchEvent(new Event('visibilitychange'));
    });
    await act(async () => {
      vi.advanceTimersByTime(10_000);
    });
    expect(document.querySelector('.slideshow-title')?.textContent).toBe('Trip · 1 / 3');

    hidden = false;
    await act(async () => {
      document.dispatchEvent(new Event('visibilitychange'));
    });
    await act(async () => {
      vi.advanceTimersByTime(4_000);
    });
    expect(document.querySelector('.slideshow-title')?.textContent).toBe('Trip · 2 / 3');
  });
});
