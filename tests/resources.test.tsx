// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  FaceReview,
  RebuildPeople,
  UndoPeople,
  RepeatedAssignments,
} from '../src/components/FaceReview';
import { DuplicatesView } from '../src/components/views/DuplicatesView';
import { MergeSuggestionsPanel } from '../src/components/views/MergeSuggestionsPanel';
import { ChatView } from '../src/components/views/ChatView';
import { ResourceControls } from '../src/components/ResourceControls';
import {
  decodedUrlSet,
  detailCache,
  releasePreviewImages,
  setCachedDetail,
} from '../src/components/lightbox/lightboxCache';
import { clearProfileMemory } from '../src/lib/profileCache';
import { getRuntime, trashAssets } from '../src/lib/api';
import { notifyTrashed, trashedTiles } from '../src/lib/trashFeedback';
import { useFeedback } from '../src/store/feedback';
import type { ResourcePolicy, RuntimeStatus } from '../src/lib/api';
import { MAX_CHAT_DRAFTS, setChatDraft, useChatDrafts } from '../src/store/chatDrafts';
import { useAppStore } from '../src/store/useAppStore';
import type { AssetDetail, ChatMessageView, PersonSummary } from '../src/types/api';

const json = (data: unknown) =>
  new Response(JSON.stringify(data), { headers: { 'Content-Type': 'application/json' } });
const store = useAppStore.getState;
const policy: ResourcePolicy = {
  mode: 'balanced',
  gpu_layers: 8,
  cpu_threads: 4,
  context: 8192,
  chat_idle_secs: 30,
  release_on_hide: true,
  auto_merge: false,
  min_appearances: 4,
};
const status: RuntimeStatus = {
  policy,
  mode: 'balanced',
  phase: 'unloaded',
  busy: false,
  active_chat_tier: 'tier2',
};
const message = (id: string): ChatMessageView => ({
  id,
  session_id: 's',
  role: 'user',
  content: id,
  plan: null,
  hits: [],
  reranked: false,
  planner_mode: null,
  elapsed_ms: null,
  created_at_ms: 1000,
});

describe('AI resources and browser memory', () => {
  beforeEach(() => {
    store().resetForTest();
  });
  afterEach(() => {
    cleanup();
    store().resetForTest();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it('explains a paused model and returns to on-demand loading when it can retry', () => {
    const controls = render(
      <ResourceControls status={{ ...status, phase: 'fallback', retry_after_secs: 42 }} />,
    );
    expect(screen.getByText('Basic · model paused for 42s')).toBeTruthy();
    controls.rerender(<ResourceControls status={status} />);
    expect(screen.getByText('Model loads when needed')).toBeTruthy();
    expect(screen.queryByText(/model paused/)).toBeNull();
  });

  it.each([
    ['Gaming', 'Saving…', '/api/admin/ai/resources'],
    ['Unload AI now', 'Releasing…', '/api/admin/ai/unload'],
  ])(
    'checks status after a lost %s response without repeating the action',
    async (label, progress, endpoint) => {
      vi.useFakeTimers();
      const refresh = vi.fn();
      window.addEventListener('tp-runtime-change', refresh);
      try {
        const fetch = vi.fn((_url: string, _init: RequestInit) => new Promise<Response>(() => {}));
        vi.stubGlobal('fetch', fetch);
        const view = render(<ResourceControls variant="chat" status={status} />);
        const button = screen.getByRole('button', { name: label }) as HTMLButtonElement;
        fireEvent.click(button);
        expect(fetch.mock.calls[0][0]).toBe(endpoint);
        expect(fetch.mock.calls[0][1].method).toBe('POST');
        expect(screen.getByText(progress)).toBeTruthy();
        if (label === 'Gaming') expect(screen.getByText('Unload AI')).toBeTruthy();
        expect(button.disabled).toBe(true);
        await act(async () => {
          await vi.advanceTimersByTimeAsync(30_001);
        });
        expect(fetch.mock.calls[0][1].signal?.aborted).toBe(true);
        expect(screen.getByRole('alert').textContent).toMatch(/could not confirm/i);
        expect(button.disabled).toBe(false);
        expect(refresh).toHaveBeenCalledTimes(1);
        const saved = {
          ...status,
          mode: 'gaming' as const,
          policy: { ...policy, mode: 'gaming' as const },
        };
        view.rerender(<ResourceControls variant="chat" status={{ ...saved, stale: true }} />);
        expect(screen.getByRole('alert')).toBeTruthy();
        view.rerender(<ResourceControls variant="chat" status={{ ...saved, automatic: true }} />);
        expect(screen.getByRole('alert')).toBeTruthy();
        view.rerender(<ResourceControls variant="chat" status={saved} />);
        view.rerender(<ResourceControls variant="chat" status={status} />);
        if (label === 'Gaming') expect(screen.queryByRole('alert')).toBeNull();
        else expect(screen.getByRole('alert')).toBeTruthy();
        await act(async () => {
          await vi.advanceTimersByTimeAsync(60_000);
        });
        expect(fetch).toHaveBeenCalledTimes(1);
      } finally {
        window.removeEventListener('tp-runtime-change', refresh);
        vi.useRealTimers();
      }
    },
  );

  it('keeps explicit resource errors below the chat toolbar until dismissed', async () => {
    vi.stubGlobal('fetch', async (url: string) => {
      if (url === '/api/chat/runtime?compact=true') return json(status);
      if (url === '/api/admin/ai/resources') {
        return Response.json(
          { error: { message: 'Please finish the active task first.' } },
          { status: 409 },
        );
      }
      return json({ items: [] });
    });
    useAppStore.setState({ user: { ...store().user!, role: 'admin' } });
    const { container } = render(<ChatView />);
    const gaming = await screen.findByRole('button', { name: 'Gaming' });
    fireEvent.click(gaming);
    const alert = await screen.findByText('Please finish the active task first.');
    expect(alert.getAttribute('role')).toBe('alert');
    expect(container.querySelector('.chat-main-topbar')?.contains(alert)).toBe(false);
    fireEvent.click(screen.getByRole('button', { name: 'Dismiss AI warning' }));
    expect(alert.isConnected).toBe(false);
    expect(document.activeElement).toBe(gaming);
  });

  it('offers a smaller chat configuration without changing tiers or reserves', async () => {
    const patches: unknown[] = [];
    vi.stubGlobal('fetch', async (url: string, init: RequestInit) => {
      if (url === '/api/admin/ai/resources') patches.push(JSON.parse(String(init.body)));
      return json(policy);
    });
    const limited = {
      ...status,
      memory_limited: true,
      lighter_layers: 12,
      policy: { ...policy, gpu_layers: 99 },
    };
    render(<ResourceControls status={limited} />);
    expect(patches).toEqual([]);
    fireEvent.click(screen.getByText('Use 12 GPU layers and 4,096 tokens'));
    await waitFor(() => expect(patches).toEqual([{ context: 4096, gpu_layers: 12 }]));
  });

  it('sends only the selected reserve and identifies an automatic Gaming override', async () => {
    const changes: unknown[] = [];
    vi.stubGlobal('fetch', async (url: string, init: RequestInit) => {
      if (url === '/api/admin/ai/resources') changes.push(JSON.parse(String(init.body)));
      return json(policy);
    });
    const host = {
      ...status,
      automatic: true,
      mode: 'gaming' as const,
      auto_supported: true,
      policy: { ...policy, auto_gaming: true, mode: 'maximum' as const },
    };
    const controls = render(<ResourceControls status={host} />);
    expect(screen.getByText(/Automatic Gaming · Basic search/)).toBeTruthy();
    fireEvent.change(screen.getByLabelText('Keep RAM available'), { target: { value: '4096' } });
    await waitFor(() => expect(changes).toEqual([{ ram_reserve_mib: 4096 }]));
    controls.rerender(<ResourceControls status={host} variant="chat" />);
    fireEvent.click(screen.getByRole('button', { name: 'Exit gaming' }));
    await waitFor(() => expect(changes[1]).toEqual({ mode: 'maximum' }));
  });

  it('runs health checks only on request and repairs only after review', async () => {
    const calls: string[] = [];
    vi.stubGlobal('fetch', async (url: string, init: RequestInit) => {
      if (url === '/api/admin/ai/health') calls.push(init.method!);
      return json({
        assets: 7,
        missing_vision_vectors: 2,
        missing_face_vectors: 1,
        missing_thumbnails: 0,
        unreadable_thumbnails: 3,
        pending_thumbnails: 0,
        empty_people: 0,
        incomplete: 0,
        failed: 0,
        pending_writes: 0,
        affected_assets: 2,
        queued: 2,
        reset_thumbnails: 0,
      });
    });
    render(<ResourceControls status={status} />);
    fireEvent.click(screen.getByText('Library health'));
    expect(calls).toEqual([]);
    fireEvent.click(screen.getByRole('button', { name: 'Check library' }));
    const repair = await screen.findByRole('button', { name: 'Queue repairs for 2 items' });
    expect(calls).toEqual(['GET']);
    expect(screen.getByText(/Skipped 3 unreadable thumbnails/)).toBeTruthy();
    fireEvent.click(repair);
    await screen.findByText(/Queued 2 items/);
    expect(calls).toEqual(['GET', 'POST']);
  });

  it('never skips an undo entry without the explicit stale decision', async () => {
    let skipped = false;
    vi.stubGlobal('fetch', async (url: string) => {
      if (url === '/api/people/history') return json(skipped ? null : [9, 'Profile change']);
      if (url === '/api/people/undo/9')
        return new Response(
          JSON.stringify({
            error: { code: 'VALIDATION', message: 'Later changes', details: { stale_entry: 9 } },
          }),
          { status: 400 },
        );
      if (url === '/api/people/history/9/skip') {
        skipped = true;
        return new Response(null, { status: 204 });
      }
      throw new Error(url);
    });
    render(<UndoPeople />);
    fireEvent.click(await screen.findByText(/Undo · Profile change/));
    const skip = await screen.findByRole('button', { name: 'Skip stale edit' });
    expect(skipped).toBe(false);
    fireEvent.click(skip);
    await waitFor(() => expect(screen.queryByText('Skip stale edit')).toBeNull());
    expect(skipped).toBe(true);
  });

  it('keeps cleanup tabs available when duplicate groups must be retried', async () => {
    let retry = false;
    vi.stubGlobal('fetch', async () =>
      json(retry ? { groups: [], total_assets: 0 } : { items: [] }),
    );
    render(<DuplicatesView />);
    expect(await screen.findByRole('alert')).toBeTruthy();
    expect(screen.queryByText('No duplicates found')).toBeNull();
    const first = screen.getByRole('tab', { name: 'Duplicates' });
    const last = screen.getByRole('tab', { name: 'Recently deleted' });
    const panel = screen.getByRole('tabpanel', { name: 'Duplicates' });
    expect(first.getAttribute('aria-controls')).toBe(panel.id);
    expect(first.tabIndex).toBe(0);
    expect(last.tabIndex).toBe(-1);
    fireEvent.keyDown(first, { key: 'ArrowLeft' });
    expect(document.activeElement).toBe(last);
    expect(last.tabIndex).toBe(0);
    fireEvent.keyDown(last, { key: 'ArrowRight' });
    expect(document.activeElement).toBe(first);
    fireEvent.keyDown(first, { key: 'End' });
    expect(document.activeElement).toBe(last);
    fireEvent.keyDown(last, { key: 'Home' });
    expect(document.activeElement).toBe(first);
    expect(first.getAttribute('aria-selected')).toBe('true');
    retry = true;
    fireEvent.click(screen.getByText('Retry'));
    expect(await screen.findByText('No duplicates found')).toBeTruthy();
    expect(screen.queryByRole('alert')).toBeNull();
  });

  it('aborts an unfinished people comparison when its panel closes', async () => {
    const signals: AbortSignal[] = [];
    vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
      if (url.endsWith('/history')) return json(null);
      if (url.endsWith('/merge-suggestions') && init?.signal) {
        signals.push(init.signal);
        return new Promise<Response>((_resolve, reject) =>
          init.signal?.addEventListener(
            'abort',
            () => {
              reject(new DOMException('Closed', 'AbortError'));
            },
            { once: true },
          ),
        );
      }
      throw new Error(url);
    });
    const panel = render(<MergeSuggestionsPanel />);
    await waitFor(() => expect(signals.length).toBeGreaterThan(0));
    panel.unmount();
    expect(signals.every((signal) => signal.aborted)).toBe(true);
  });

  it('offers retry for an invalid sample response and survives the next comparison', async () => {
    let first = true;
    vi.stubGlobal('fetch', async (url: string) => {
      if (url === '/api/people/history') return json(null);
      if (url.endsWith('merge-suggestions'))
        return json({
          items: ['b', 'c'].map((id, i) => ({
            keep: { id: 'a', name: 'Ana', face_count: 8 },
            merge: { id, name: id, face_count: 3 },
            similarity: 0.65 - i * 0.01,
            confidence: 0.5,
          })),
        });
      if (url.endsWith('/b/samples') && first) {
        first = false;
        return json({});
      }
      if (url.endsWith('/samples')) return json([url.split('/')[3]]);
      throw new Error(url);
    });
    render(<MergeSuggestionsPanel />);
    fireEvent.click(await screen.findByText('Compare one pair at a time'));
    fireEvent.click(await screen.findByText('Retry samples'));
    expect(await screen.findByAltText('Sample of b')).toBeTruthy();
    fireEvent.click(screen.getByText('Skip for now'));
    expect(screen.queryByAltText('Sample of b')).toBeNull();
    expect(await screen.findByAltText('Sample of c')).toBeTruthy();
  });

  it('keeps skipped comparisons available and records only an explicit different-person vote', async () => {
    const votes: unknown[] = [];
    vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
      if (url === '/api/people/history') return json(null);
      if (url.endsWith('/samples')) return json(['sample']);
      if (url.endsWith('merge-suggestions'))
        return json({
          items: [
            {
              keep: { id: 'a', name: 'Ana', face_count: 6, updated_at_ms: 21 },
              merge: { id: 'b', face_count: 3, updated_at_ms: 22 },
              similarity: 0.62,
              confidence: 0.5,
            },
          ],
        });
      if (url.endsWith('merge-suggestions/dismiss')) {
        votes.push(JSON.parse(String(init?.body)));
        return new Response(null, { status: 204 });
      }
      throw new Error(url);
    });
    render(<MergeSuggestionsPanel />);
    fireEvent.click(await screen.findByText('Compare one pair at a time'));
    await screen.findByText(/50% of sampled faces agree/);
    fireEvent.click(screen.getByText('Skip for now'));
    expect(votes).toHaveLength(0);
    fireEvent.click(screen.getByText('Review skipped pairs'));
    fireEvent.click(screen.getByText('Different people'));
    await screen.findByText('Nothing to check');
    expect(votes).toEqual([{ person_a: 'a', person_b: 'b', expected_versions: { a: 21, b: 22 } }]);
  });

  it('reuses the new surviving profile and rejects a decision on a stale card', async () => {
    const writes: unknown[] = [];
    const person = (id: string, updated_at_ms: number) => ({
      id,
      name: id === 'a' ? 'Ana' : null,
      updated_at_ms,
      face_count: 3,
    });
    vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
      if (url === '/api/people/history') return json(null);
      if (url.endsWith('/samples')) return json([]);
      if (url.endsWith('merge-suggestions'))
        return json({
          items: ['b', 'c'].map((id) => ({
            keep: person('a', 11),
            merge: person(id, 7),
            similarity: 0.81,
            confidence: 0.92,
          })),
        });
      if (url === '/api/people/merge-batch') {
        writes.push(JSON.parse(String(init?.body)));
        if (writes.length === 1) return json({ merged: 1, people: [person('a', 12)] });
        return new Response('{}', { status: 409 });
      }
      throw new Error(url);
    });
    render(<MergeSuggestionsPanel />);
    fireEvent.click(await screen.findByText('Compare one pair at a time'));
    fireEvent.click(await screen.findByText('Same person · Merge'));
    await screen.findByText('1 comparison left');
    fireEvent.click(screen.getByText('Same person · Merge'));
    expect(await screen.findByText('Refresh matches')).toBeTruthy();
    expect(writes).toEqual([
      { groups: [['a', ['b']]], expected_versions: { a: 11, b: 7 } },
      { groups: [['a', ['c']]], expected_versions: { a: 12, c: 7 } },
    ]);
  });

  it('shows retry instead of the empty state after suggestions fail', async () => {
    let count = 0;
    vi.stubGlobal('fetch', async (url: string) => {
      if (url === '/api/people/history') return json(null);
      if (!count++) throw new Error('Offline');
      return json({ items: [] });
    });
    render(<MergeSuggestionsPanel />);
    const retry = await screen.findByText('Retry');
    expect(screen.queryByText('Nothing to check')).toBeNull();
    fireEvent.click(retry);
    await screen.findByText('Nothing to check');
  });

  it('preserves Undo for confirmed batches and counts only the selected stack tile', async () => {
    const calls: unknown[] = [];
    const selected = Array.from({ length: 2001 }, (_, i) => String(i));
    vi.stubGlobal('fetch', async (url: string, init: RequestInit) => {
      const body = JSON.parse(String(init.body));
      if (url === '/api/trash/restore') {
        calls.push(body);
        return json({ restored_count: 2 });
      }
      if (body.asset_ids.length === 1) throw new TypeError('Offline');
      return json({ trashed_count: 2, trashed_ids: ['1', 'stack-other'], deleted_at_ms: 42 });
    });
    const result = await trashAssets(selected, true);
    expect(result.incomplete).toBe(true);
    expect(trashedTiles(result, selected)).toEqual(['1']);
    expect(trashedTiles({ trashed_count: 0 }, ['1'])).toEqual([]);
    notifyTrashed(result, 'Moved 2 items to Trash');
    const toast = useFeedback.getState().toasts.at(-1);
    expect(toast?.message).toContain('could not be confirmed');
    await toast?.undo?.();
    expect(calls).toEqual([{ asset_ids: ['1', 'stack-other'], undo_deleted_at_ms: 42 }]);
    useFeedback.getState().clearAll();
  });

  it('offers an explicit lower-memory configuration and usable starter questions in Basic', async () => {
    const patches: unknown[] = [];
    useAppStore.setState({
      user: {
        id: 'user',
        display_name: 'Admin',
        username: 'admin',
        role: 'admin',
        avatar_color: '#123456',
      },
    });
    vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
      if (url === '/api/chat/runtime?compact=true')
        return json({
          ...status,
          memory_limited: true,
          lighter_layers: 8,
          phase: 'basic',
          policy: { ...policy, gpu_layers: 99 },
        });
      if (url === '/api/admin/ai/resources') patches.push(JSON.parse(String(init?.body)));
      return json({ items: [] });
    });
    render(<ChatView />);
    const lower = await screen.findByRole('button', { name: 'Use 8 GPU layers and 4,096 tokens' });
    expect(screen.getByText('My favorites')).toBeTruthy();
    expect(screen.queryByText('Explore nature & scenes')).toBeNull();
    expect(patches).toEqual([]);
    fireEvent.click(lower);
    await waitFor(() => expect(patches).toEqual([{ context: 4096, gpu_layers: 8 }]));
  });

  it('keeps chat load options stable while another window is waiting for a reply', () => {
    vi.stubGlobal('fetch', async () => json({ items: [] }));
    render(<ResourceControls status={{ ...status, busy: true }} />);
    for (const label of ['Chat GPU layers', 'Chat CPU threads', 'Text context']) {
      expect((screen.getByLabelText(label) as HTMLSelectElement).disabled).toBe(true);
    }
    expect((screen.getByLabelText('Unload AI now') as HTMLButtonElement).disabled).toBe(false);
  });

  it('uses saved-data starters on a fresh Basic library without waiting for image analysis', async () => {
    vi.stubGlobal('fetch', async (url: string) =>
      json(
        url === '/api/chat/runtime?compact=true'
          ? { ...status, active_chat_tier: 'tier0', phase: 'basic' }
          : { items: [] },
      ),
    );
    render(<ChatView />);
    expect(await screen.findByText('Basic · no chat model')).toBeTruthy();
    expect(screen.getByText('Newest photos')).toBeTruthy();
    expect(screen.getByText('Last two weeks')).toBeTruthy();
    expect(screen.getByText('My favorites')).toBeTruthy();
    expect(screen.getByRole('button', { name: /^Videos/ })).toBeTruthy();
    expect(screen.queryByText('Explore nature & scenes')).toBeNull();
  });

  it('opens chat with only the status and session list, including for a configured tier', async () => {
    const requests: string[] = [];
    vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
      requests.push(`${init?.method ?? 'GET'} ${url}`);
      return json(url === '/api/chat/runtime?compact=true' ? status : { items: [] });
    });
    render(<ChatView />);
    expect(await screen.findByText('Model loads when needed')).toBeTruthy();
    expect(screen.getByText('Newest photos')).toBeTruthy();
    expect(screen.getByText(/only the waterfall search may load/i)).toBeTruthy();
    expect(screen.getByRole('button', { name: /Camera settings.*ISO 400/ })).toBeTruthy();
    expect(screen.getByRole('button', { name: /Search text inside photos.*OPEN/ })).toBeTruthy();
    expect(screen.getByText('Explore nature & scenes')).toBeTruthy();
    expect(requests.sort()).toEqual([
      'GET /api/chat/runtime?compact=true',
      'GET /api/chat/sessions',
    ]);
  });

  it('keeps the Balanced startup hint out of Maximum mode', async () => {
    vi.stubGlobal('fetch', async (url: string) =>
      json(
        url === '/api/chat/runtime?compact=true' ? { ...status, mode: 'maximum' } : { items: [] },
      ),
    );
    render(<ChatView />);
    expect(await screen.findByText('Explore nature & scenes')).toBeTruthy();
    expect(screen.queryByText(/only the waterfall search may load/i)).toBeNull();
  });

  it('lets the first prompt pick between identical names without opening a second thread', async () => {
    const sends: Array<{ content: string; person_choices?: Record<string, string> }> = [];
    let creates = 0;
    vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
      if (url === '/api/chat/runtime?compact=true') return json(status);
      if (url === '/api/chat/sessions') {
        if (init?.method !== 'POST') return json({ items: [] });
        creates++;
        return json({ session: { id: 's', title: 'Alex', created_at_ms: 1, updated_at_ms: 2 } });
      }
      if (url === '/api/chat/sessions/s/messages') {
        sends.push(JSON.parse(String(init?.body)));
        if (sends.length === 1)
          return new Response(
            JSON.stringify({
              error: {
                code: 'VALIDATION',
                message: 'Which Alex?',
                details: {
                  choose_person: 'alex',
                  people: [
                    { id: 'p1', name: 'Alex', face_count: 9 },
                    { id: 'p2', name: 'Alex', face_count: 3 },
                  ],
                },
              },
            }),
            { status: 400 },
          );
        return json({
          user_message: message('u'),
          assistant_message: { ...message('r'), role: 'assistant', content: 'Found Alex' },
          active_filters: null,
          reranked: false,
        });
      }
      throw new Error(url);
    });
    render(<ChatView />);
    await screen.findByText('Model loads when needed');
    const prompt = screen.getByRole('textbox');
    fireEvent.change(prompt, { target: { value: 'Photos of Alex' } });
    fireEvent.submit(prompt.closest('form')!);
    const pick = await screen.findByText('Alex · 2');
    fireEvent.click(pick);
    await screen.findByText('Found Alex');
    expect(sends[1]).toMatchObject({ content: 'Photos of Alex', person_choices: { alex: 'p2' } });
    expect(store().chatChoice).toBeNull();
    expect(creates).toBe(1);
  });

  it('cancels open photo, undo and repeated assignment reads when leaving People', async () => {
    const signals = new Map<string, AbortSignal>();
    vi.stubGlobal('fetch', (url: string, init: RequestInit) => {
      signals.set(url, init.signal!);
      return new Promise<Response>(() => {});
    });
    const view = render(
      <>
        <FaceReview assetId="photo" admin />
        <UndoPeople />
        <RepeatedAssignments />
      </>,
    );
    fireEvent.click(screen.getByText('Check repeated assignments in one photo'));
    await waitFor(() => expect(signals.size).toBe(3));
    const conflicts = signals.get('/api/people/assignment-conflicts?offset=0')!;
    expect(conflicts.aborted).toBe(false);
    fireEvent.click(screen.getByText('Check repeated assignments in one photo'));
    await waitFor(() => expect(conflicts.aborted).toBe(true));
    expect(signals.get('/api/assets/photo/faces')?.aborted).toBe(false);
    view.unmount();
    expect([...signals.values()].every((s) => s.aborted)).toBe(true);
  });

  it('refreshes a face changed on another device without resubmitting a correction', async () => {
    let edits = 0;
    vi.stubGlobal('fetch', async (url: string) => {
      if (url === '/api/assets/photo/faces') {
        return json([
          { id: 'f', person_id: edits ? 'updated' : 'p', person_name: edits ? 'Ann' : 'Lin' },
        ]);
      }
      if (url.endsWith('/reassign')) {
        edits++;
        return new Response('Face changed', { status: 409 });
      }
      if (url === '/api/people/history') return json(null);
      if (url.startsWith('/api/people?')) return json({ items: [] });
      throw new Error(url);
    });
    render(<FaceReview assetId="photo" admin />);
    fireEvent.click(await screen.findByRole('button', { name: /Lin/ }));
    fireEvent.click(screen.getByRole('button', { name: 'Not this person' }));
    expect(await screen.findByRole('button', { name: /Ann/ })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Not this person' })).toBeNull();
    expect(edits).toBe(1);
    useFeedback.getState().clearAll();
  });

  it('paginates a repeated assignment, unassigns only the chosen face and refreshes', async () => {
    const pages: number[] = [];
    const edits: string[] = [];
    vi.stubGlobal('fetch', async (url: string) => {
      if (url.startsWith('/api/people/assignment-conflicts')) {
        const offset = Number(new URL(url, 'http://localhost').searchParams.get('offset'));
        pages.push(offset);
        const total = edits.length ? 100 : 101;
        return json(
          Array.from({ length: Math.min(total - offset, 100) }, (_, i) => ({
            name: 'Alex',
            person_id: 'p',
            asset_id: `a${i + offset}`,
            face_ids: ['original', `wrong${i + offset}`],
            total,
          })),
        );
      }
      if (url.endsWith('/reassign')) {
        edits.push(url);
        return json({});
      }
      throw new Error(url);
    });
    render(<RepeatedAssignments />);
    fireEvent.click(screen.getByText('Check repeated assignments in one photo'));
    await screen.findByText('1 of 101');
    for (let i = 0; i < 100; i++) fireEvent.click(screen.getByText('Next'));
    await screen.findByText('101 of 101');
    fireEvent.click(screen.getByRole('button', { name: 'Unassign face 2' }));
    await screen.findByText('100 of 100');
    expect(edits).toEqual(['/api/people/p/faces/wrong100/reassign']);
    expect(pages).toEqual([0, 100, 100, 0]);
    useFeedback.getState().clearAll();
  });

  it('preserves the cursor across a failed page, deduplicates and stops at the final page', async () => {
    const requests: Array<{ cursor?: unknown }> = [];
    const cursor = { kind: 'ranked', token: 'search-token', position: 1 };
    vi.stubGlobal('fetch', async (_url: string, init: RequestInit) => {
      requests.push(JSON.parse(String(init.body)));
      if (requests.length === 2) throw new Error('Connection lost');
      return json({
        items: (requests.length === 1 ? ['a'] : ['a', 'b']).map((id) => ({ asset: { id } })),
        next_cursor: requests.length === 1 ? cursor : null,
        total_count: 3,
        partial: requests.length === 1,
      });
    });
    await store().runSearch({ mode: 'ocr', query: 'receipt' });
    await expect(store().loadMoreSearch()).rejects.toThrow();
    expect(store().searchError).toBeTruthy();
    await store().loadMoreSearch();
    await store().loadMoreSearch();
    expect(requests.map((r) => r.cursor)).toEqual([undefined, cursor, cursor]);
    expect(store().searchResponse?.items.map((h) => h.asset.id)).toEqual(['a', 'b']);
    expect(store().searchError).toBeNull();
  });

  it('can skip a photo check without cancelling or resending the search', async () => {
    useAppStore.setState({ activeChatSessionId: 's' });
    let finish!: (res: Response) => void;
    const pending = new Promise<Response>((resolve) => {
      finish = resolve;
    });
    let requestId: string | null = null;
    const posts: string[] = [];
    vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
      const id = new Headers(init?.headers).get('X-Chat-Request');
      if (init?.method === 'POST') posts.push(url);
      if (url === '/api/chat/sessions/s/messages') {
        requestId = id;
        return pending;
      }
      if (url === '/api/chat/runtime?compact=true') {
        return json(
          id && id === requestId
            ? { ...status, phase: 'working', busy: true, reviewing: true }
            : status,
        );
      }
      if (url === `/api/chat/skip-review/${requestId}`) {
        if (posts.length === 2) throw new Error('Connection lost');
        return new Response(null, { status: 204 });
      }
      return json({ items: [] });
    });
    const sent = store().sendChatPrompt('Show me my best photos');
    expect(requestId).toBeTruthy();
    render(<ChatView />);
    const skip = await screen.findByRole('button', { name: 'Show results now' });
    expect(screen.getByText('Checking photos…')).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Stop' })).toBeTruthy();
    fireEvent.click(skip);
    await waitFor(() => expect((skip as HTMLButtonElement).disabled).toBe(false));
    fireEvent.click(skip);
    expect(await screen.findByText('Opening results…')).toBeTruthy();
    expect(store().chatSending).toBe(true);
    await act(async () => {
      finish(
        json({
          user_message: message('u'),
          assistant_message: {
            ...message('a'),
            role: 'assistant',
            content: 'Here are the original matches.',
          },
          active_filters: null,
          reranked: false,
        }),
      );
      await sent;
    });
    expect(screen.getByText('Here are the original matches.')).toBeTruthy();
    expect(screen.queryByText('Photos checked')).toBeNull();
    expect(store().chatSending).toBe(false);
    expect(posts).toEqual([
      '/api/chat/sessions/s/messages',
      `/api/chat/skip-review/${requestId}`,
      `/api/chat/skip-review/${requestId}`,
    ]);
    useFeedback.getState().clearAll();
  });

  it('stops from the composer without resubmitting the restored draft', async () => {
    useAppStore.setState({ activeChatSessionId: 's' });
    const posts: string[] = [];
    let requestId: string | null = null;
    vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
      if (init?.method === 'POST') posts.push(url);
      if (url === '/api/chat/sessions/s/messages') {
        requestId = new Headers(init?.headers).get('X-Chat-Request');
        return new Promise<Response>((_, reject) => {
          init?.signal?.addEventListener('abort', () => reject(new DOMException('', 'AbortError')));
        });
      }
      if (url.startsWith('/api/chat/stop/')) return new Response(null, { status: 204 });
      return json(url.startsWith('/api/chat/runtime') ? status : { items: [] });
    });
    render(<ChatView />);
    const prompt = screen.getByRole('textbox', { name: 'Ask AI prompt' }) as HTMLTextAreaElement;
    fireEvent.change(prompt, { target: { value: 'Photos of sailboats' } });
    fireEvent.click(screen.getByRole('button', { name: 'Send' }));
    const stop = await screen.findByRole('button', { name: 'Stop' });
    expect(requestId).toBeTruthy();
    expect(fireEvent.click(stop)).toBe(false);
    const send = (await screen.findByRole('button', { name: 'Send' })) as HTMLButtonElement;
    expect(send).not.toBe(stop);
    expect(send.disabled).toBe(false);
    expect(prompt.value).toBe('Photos of sailboats');
    expect(store().chatSending).toBe(false);
    expect(store().chatMessages).toEqual([]);
    expect(posts).toEqual(['/api/chat/sessions/s/messages', `/api/chat/stop/${requestId}`]);
  });

  it('targets Stop to the active request and discards a response racing with cancellation', async () => {
    useAppStore.setState({ activeChatSessionId: 's' });
    let finish!: (res: Response) => void;
    let requestId: string | null = null;
    const stopped: string[] = [];
    const pending = new Promise<Response>((resolve) => {
      finish = resolve;
    });
    vi.stubGlobal('fetch', (url: string, init?: RequestInit) => {
      if (url === '/api/chat/sessions/s/messages') {
        requestId = new Headers(init?.headers).get('X-Chat-Request');
        return pending;
      }
      stopped.push(`${init?.method} ${url}`);
      return Promise.resolve(new Response(null, { status: 204 }));
    });
    const send = store().sendChatPrompt('last weekend');
    expect(requestId).toBeTruthy();
    store().abortChatPrompt();
    expect(stopped).toEqual([`POST /api/chat/stop/${requestId}`]);
    finish(json({ user_message: message('old'), assistant_message: message('late') }));
    // Even a fetch implementation that ignored cancellation must not deliver
    // the stale payload to the caller or to the conversation.
    await expect(send).rejects.toMatchObject({ name: 'AbortError' });
    expect(store().chatSending).toBe(false);
    expect(store().chatMessages).toEqual([]);
    expect(store().chatError).toBeNull();
  });

  it('pages older rows without duplicates, then bounds retained history on the next turn', async () => {
    const recent = Array.from({ length: 40 }, (_, i) => message(String(i)));
    useAppStore.setState({ activeChatSessionId: 's', chatMessages: recent, chatHasOlder: true });
    vi.stubGlobal('fetch', async (url: string) => {
      if (url === '/api/chat/sessions/s?offset=40&before_message_id=0')
        return json({ messages: [message('older'), message('0')], has_older: false });
      if (url.endsWith('/messages'))
        return json({
          user_message: message('new'),
          assistant_message: { ...message('reply'), role: 'assistant' },
        });
      throw new Error(url);
    });
    await store().loadOlderMessages();
    expect(store().chatMessages).toHaveLength(41);
    expect(store().chatMessages[0].id).toBe('older');
    expect(store().chatHasOlder).toBe(false);
    await store().sendChatPrompt('new');
    expect(store().chatMessages).toHaveLength(40);
    expect(store().chatMessages.at(-1)?.id).toBe('reply');
    expect(store().chatHasOlder).toBe(true);
  });

  it('aborts superseded chat pages and never sends to the previous conversation during a switch', async () => {
    const requests: { signal: AbortSignal; send: (res: Response) => void }[] = [];
    vi.stubGlobal(
      'fetch',
      (_url: string, init: RequestInit) =>
        new Promise<Response>((send) => requests.push({ signal: init.signal!, send })),
    );
    useAppStore.setState({ activeChatSessionId: 'old', chatMessages: [message('saved')] });
    const early = store().selectChatSession('early');
    const late = store().selectChatSession('late');
    expect(requests[0].signal.aborted).toBe(true);
    expect(store().chatOpeningId).toBe('late');
    await expect(store().sendChatPrompt('wrong destination')).rejects.toThrow(/open/);
    expect(requests).toHaveLength(2);
    requests[0].send(json({ session: { id: 'early' }, messages: [] }));
    await early;
    expect(store().chatOpeningId).toBe('late');
    store().releaseChatHistory();
    expect(requests[1].signal.aborted).toBe(true);
    requests[1].send(json({ session: { id: 'late' }, messages: [] }));
    await late;
    expect(store().chatOpeningId).toBeNull();
    expect(store().activeChatSessionId).toBe('old');
    expect(store().chatMessages[0].id).toBe('saved');
  });

  it('does not revive a deleted conversation when opening it finishes late', async () => {
    let finish!: (res: Response) => void;
    vi.stubGlobal('fetch', (_url: string, init: RequestInit) =>
      init.method === 'DELETE'
        ? Promise.resolve(new Response(null, { status: 204 }))
        : new Promise<Response>((send) => {
            finish = send;
          }),
    );
    useAppStore.setState({ activeChatSessionId: 'old', chatMessages: [message('saved')] });
    const opening = store().selectChatSession('gone');
    await store().removeChatSession('gone');
    finish(json({ session: { id: 'gone' }, messages: [] }));
    await opening;
    expect(store().chatOpeningId).toBeNull();
    expect(store().activeChatSessionId).toBe('old');
    expect(store().chatMessages[0].id).toBe('saved');
  });

  it.each([true, false])(
    'only measures prompt height without browser support (native %s)',
    async (native) => {
      vi.stubGlobal('CSS', {
        ...globalThis.CSS,
        supports: (key: string) => native && key === 'field-sizing',
      });
      vi.stubGlobal('fetch', async (url: string) =>
        json(url.startsWith('/api/chat/runtime') ? status : { items: [] }),
      );
      render(<ChatView />);
      const input = screen.getByLabelText('Ask AI prompt') as HTMLTextAreaElement;
      const measure = vi.fn(() => 220);
      Object.defineProperty(input, 'scrollHeight', { get: measure });
      fireEvent.change(input, { target: { value: 'a very long question' } });
      expect(measure).toHaveBeenCalledTimes(native ? 0 : 1);
      expect(input.style.height).toBe(native ? '' : '180px');
      measure.mockReturnValue(20);
      fireEvent.change(input, { target: { value: '' } });
      expect(input.style.height).toBe(native ? '' : '44px');
      await screen.findByText('Model loads when needed');
    },
  );

  it('keeps unsent text with its own chat across navigation and clears it when the profile changes', async () => {
    const session = { id: 'saved', title: 'Saved chat', created_at_ms: 1, updated_at_ms: 1 };
    vi.stubGlobal('fetch', async (url: string) => {
      if (url === '/api/chat/runtime?compact=true') return json(status);
      if (url === '/api/chat/sessions') return json({ items: [session] });
      if (url.startsWith('/api/chat/sessions/saved')) return json({ session, messages: [] });
      return new Response(null, { status: 204 });
    });
    const input = () => screen.getByLabelText('Ask AI prompt') as HTMLTextAreaElement;
    const view = render(<ChatView />);
    fireEvent.change(input(), { target: { value: 'a new question' } });
    await act(async () => store().selectChatSession('saved'));
    expect(input().value).toBe('');
    fireEvent.change(input(), { target: { value: 'a follow up' } });
    view.unmount();
    render(<ChatView />);
    expect(input().value).toBe('a follow up');
    await act(async () => store().selectChatSession(null));
    expect(input().value).toBe('a new question');
    act(() => clearProfileMemory());
    expect(input().value).toBe('');
    expect(useChatDrafts.getState().drafts.size).toBe(0);
  });

  it('shows older filter labels without letting them remove the current filters', async () => {
    const sent: string[] = [];
    const saved = { id: 's', title: 'Locations', created_at_ms: 1, updated_at_ms: 1 };
    const filters = {
      location_query: 'Kyoto',
      semantic_query: null,
      ocr_terms: null,
      person_names: [],
      camera_model: null,
      tags: [],
      kind: null,
      favorite: null,
      date_from_ms: null,
      date_to_ms: null,
      clear_prior_filters: false,
      assistant_reply: 'Kyoto',
      follow_up_suggestions: [],
    };
    useAppStore.setState({
      chatSessions: [saved],
      activeChatSessionId: 's',
      chatActiveFilters: filters,
      chatMessages: [
        { ...message('previous'), role: 'assistant', plan: { ...filters, location_query: 'Rome' } },
        { ...message('current'), role: 'assistant', plan: filters },
      ],
    });
    vi.stubGlobal('fetch', async (url: string, init: RequestInit) => {
      if (url === '/api/chat/runtime?compact=true') return json(status);
      if (url === '/api/chat/sessions') return json({ items: [saved] });
      if (url === '/api/chat/sessions/s/messages') {
        sent.push(JSON.parse(String(init.body)).content);
        return json({
          user_message: message('remove'),
          assistant_message: { ...message('done'), role: 'assistant' },
          active_filters: null,
        });
      }
      return new Response(null, { status: 204 });
    });
    render(<ChatView />);
    expect(screen.getByText('Location: Rome').closest('button')).toBeNull();
    const edits = screen.getAllByRole('button', { name: 'Remove Location: Kyoto' });
    expect(edits).toHaveLength(2);
    fireEvent.click(edits[0]);
    await waitFor(() => expect(store().chatSending).toBe(false));
    expect(sent).toEqual(['Remove the Location: Kyoto filter']);
    expect(screen.queryByRole('button', { name: 'Remove Location: Kyoto' })).toBeNull();
    expect(screen.getByText('Location: Kyoto').closest('button')).toBeNull();
  });

  it('keeps a failed first question editable, then clears only the successfully submitted text', async () => {
    const session = { id: 's', title: 'Snow', created_at_ms: 1, updated_at_ms: 1 };
    let fail = true;
    vi.stubGlobal('fetch', async (url: string) => {
      if (url === '/api/chat/sessions') return json({ session });
      if (fail) throw new Error('Unavailable');
      return json({ user_message: message('user'), assistant_message: message('reply') });
    });
    setChatDraft(null, ' snow ');
    await expect(store().sendChatPrompt('snow')).rejects.toThrow();
    expect(store().activeChatSessionId).toBe('s');
    expect(useChatDrafts.getState().drafts.get('s')).toBe(' snow ');
    expect(useChatDrafts.getState().drafts.has(null)).toBe(false);
    fail = false;
    await store().sendChatPrompt('Clear filters');
    expect(useChatDrafts.getState().drafts.get('s')).toBe(' snow ');
    await store().sendChatPrompt('snow');
    expect(useChatDrafts.getState().drafts.size).toBe(0);
  });

  describe('lost chat reply recovery', () => {
    const session = { id: 's', title: 'Snow', active_filters: { semantic_query: 'snow' } };
    const user = { ...message('u'), content: 'snow' };
    const answer = { ...message('a'), role: 'assistant' as const, reranked: true };
    const history = () => json({ session, messages: [user, answer], more_hits: ['a'] });
    const conflict = () =>
      new Response(JSON.stringify({ error: { details: { refresh_conversation: true } } }), {
        status: 409,
      });

    it('recovers a dropped first answer and uses its id for an intentional repeat', async () => {
      const anchors: string[] = [];
      let reads = 0;
      vi.stubGlobal('fetch', async (url: string, init: RequestInit) => {
        if (url === '/api/chat/sessions') return json({ session });
        if (url === '/api/chat/sessions/s') {
          reads++;
          return history();
        }
        anchors.push(JSON.parse(String(init.body)).after_message_id);
        if (anchors.length === 1) throw new TypeError('Network error');
        return json({ user_message: message('u2'), assistant_message: { ...answer, id: 'a2' } });
      });
      setChatDraft(null, ' snow ');
      const saved = await store().sendChatPrompt('snow');
      expect(saved.assistant_message.has_more_hits).toBe(true);
      expect(store().chatMessages.map((m) => m.id)).toEqual(['u', 'a']);
      expect(store().chatLastReranked).toBe(true);
      expect(store().chatActiveFilters).toEqual(session.active_filters);
      expect(store().chatError).toBeNull();
      expect(useChatDrafts.getState().drafts.size).toBe(0);
      expect(anchors).toEqual(['']);
      await store().sendChatPrompt('snow');
      expect(anchors).toEqual(['', 'a']);
      expect(reads).toBe(1);
    });

    it('does not confuse the old identical pair with a saved retry after reconnecting', async () => {
      useAppStore.setState({ activeChatSessionId: 's', chatMessages: [user, answer] });
      setChatDraft('s', 'snow');
      const anchors: string[] = [];
      vi.stubGlobal('fetch', async (url: string, init: RequestInit) => {
        if (url.endsWith('/messages')) {
          anchors.push(JSON.parse(String(init.body)).after_message_id);
          return anchors.length === 1 ? new Response('', { status: 502 }) : conflict();
        }
        return anchors.length === 1
          ? history()
          : json({
              session,
              messages: [answer, { ...user, id: 'u2' }, { ...answer, id: 'a2' }],
              has_older: true,
            });
      });
      await expect(store().sendChatPrompt('snow')).rejects.toMatchObject({ status: 502 });
      expect(store().chatFailedPrompt).toBe('snow');
      expect(store().chatMessages.map((m) => m.id)).toEqual(['u', 'a']);
      expect(useChatDrafts.getState().drafts.get('s')).toBe('snow');
      await store().sendChatPrompt('snow');
      expect(anchors).toEqual(['a', 'a']);
      expect(store().chatMessages.map((m) => m.id)).toEqual(['u', 'a', 'u2', 'a2']);
      expect(store().chatFailedPrompt).toBeNull();
      expect(useChatDrafts.getState().drafts.has('s')).toBe(false);
    });

    it('shows newer work from another window and keeps even an identical draft for review', async () => {
      useAppStore.setState({ activeChatSessionId: 's' });
      setChatDraft('s', ' snow ');
      vi.stubGlobal('fetch', async (url: string) =>
        url.endsWith('/messages') ? conflict() : history(),
      );
      await expect(store().sendChatPrompt('snow')).rejects.toThrow(/conversation changed/i);
      expect(store().chatMessages.map((m) => m.id)).toEqual(['u', 'a']);
      expect(store().chatFailedPrompt).toBeNull();
      expect(store().chatActiveFilters).toEqual(session.active_filters);
      expect(useChatDrafts.getState().drafts.get('s')).toBe(' snow ');
    });

    it('ignores a late history response after Stop', async () => {
      useAppStore.setState({ activeChatSessionId: 's' });
      setChatDraft('s', 'snow');
      let finish!: (res: Response) => void;
      vi.stubGlobal('fetch', async (url: string) => {
        if (url.endsWith('/messages')) throw new SyntaxError('incomplete response');
        if (url.includes('/stop/')) return new Response(null, { status: 204 });
        return new Promise<Response>((resolve) => {
          finish = resolve;
        });
      });
      const sent = store().sendChatPrompt('snow');
      await waitFor(() => expect(finish).toBeDefined());
      store().abortChatPrompt();
      finish(history());
      await expect(sent).rejects.toThrow();
      expect(store().chatMessages).toEqual([]);
      expect(store().chatError).toBeNull();
      expect(useChatDrafts.getState().drafts.get('s')).toBe('snow');
    });

    it('keeps person choices and busy errors out of recovery', async () => {
      useAppStore.setState({ activeChatSessionId: 's' });
      const fetch = vi.fn(
        async () => new Response(JSON.stringify({ error: { message: 'Busy' } }), { status: 409 }),
      );
      vi.stubGlobal('fetch', fetch);
      await expect(store().sendChatPrompt('snow')).rejects.toThrow('Busy');
      fetch.mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            error: {
              message: 'Which Sam?',
              details: { choose_person: 'sam', people: [{ id: 'p' }] },
            },
          }),
          { status: 400 },
        ),
      );
      await expect(store().sendChatPrompt('Sam')).rejects.toThrow('Which Sam?');
      expect(store().chatChoice?.key).toBe('sam');
      expect(fetch).toHaveBeenCalledTimes(2);
    });
  });

  it('keeps a complete Unicode character at the end of a new conversation title', async () => {
    const title = 'a'.repeat(47) + '\u{1F5FB}';
    const prompt = title + ' in winter';
    vi.stubGlobal('fetch', async (url: string, init: RequestInit) => {
      if (url === '/api/chat/sessions') {
        expect(JSON.parse(String(init.body)).title).toBe(title);
        return json({ session: { id: 's', title, created_at_ms: 1, updated_at_ms: 1 } });
      }
      expect(url).toBe('/api/chat/sessions/s/messages');
      expect(JSON.parse(String(init.body)).content).toBe(prompt);
      return json({ user_message: message('user'), assistant_message: message('reply') });
    });
    await store().sendChatPrompt(prompt);
    expect(store().activeChatSessionId).toBe('s');
  });

  it('caps drafts without evicting unsent text and counts Unicode characters like the server', async () => {
    vi.stubGlobal('fetch', async (url: string) => {
      if (url === '/api/chat/runtime?compact=true') return json(status);
      if (url === '/api/chat/sessions') return json({ items: [] });
      return new Response(null, { status: 204 });
    });
    for (let i = 0; i < MAX_CHAT_DRAFTS; i++) expect(setChatDraft(String(i), 'saved')).toBe(true);
    expect(setChatDraft(null, 'over the limit')).toBe(false);
    expect(useChatDrafts.getState().drafts.get('0')).toBe('saved');
    render(<ChatView />);
    const input = screen.getByLabelText('Ask AI prompt') as HTMLTextAreaElement;
    expect(input.disabled).toBe(true);
    act(() => {
      setChatDraft('0', '');
    });
    expect(input.disabled).toBe(false);
    const send = screen.getByRole('button', { name: 'Send' }) as HTMLButtonElement;
    fireEvent.change(input, { target: { value: '🗻'.repeat(2000) } });
    expect(send.disabled).toBe(false);
    fireEvent.change(input, { target: { value: 'a'.repeat(2001) } });
    expect(send.disabled).toBe(true);
    expect(await screen.findByText(/Shorten your question/)).toBeTruthy();
  });

  it('leaves New Chat unsaved and protects conversations from accidental deletion', async () => {
    const session = { id: 's', title: 'Saved chat', created_at_ms: 1, updated_at_ms: 1 };
    const writes: string[] = [];
    vi.stubGlobal('fetch', async (url: string, init: RequestInit) => {
      if (url === '/api/chat/runtime?compact=true') return json(status);
      if (init.method !== 'GET') writes.push(url);
      if (url === '/api/chat/sessions') return json({ items: [session] });
      return new Response(null, { status: 204 });
    });
    useAppStore.setState({ activeChatSessionId: 's', chatMessages: [message('saved')] });
    render(<ChatView />);
    if (screen.queryByLabelText('Show conversations'))
      fireEvent.click(screen.getByLabelText('Show conversations'));
    fireEvent.click(await screen.findByLabelText('Delete Saved chat'));
    expect(useFeedback.getState().confirm?.message).toContain('Saved chat');
    await act(async () => useFeedback.getState().answer(false));
    expect(store().activeChatSessionId).toBe('s');
    fireEvent.click(screen.getAllByRole('button', { name: 'New Chat' })[0]);
    fireEvent.click(screen.getAllByRole('button', { name: 'New Chat' })[0]);
    expect(store().activeChatSessionId).toBeNull();
    expect(store().chatMessages).toEqual([]);
    expect(writes).toEqual([]);
    expect(store().chatSessions).toEqual([session]);
  });

  it('retains a compact preview when a reply arrives after leaving Chat', async () => {
    const recent = Array.from({ length: 40 }, (_, i) => message(String(i)));
    useAppStore.setState({ activeChatSessionId: 's', chatMessages: recent });
    const hits = Array.from({ length: 100 }, (_, i) => ({ asset: { id: String(i) } }));
    vi.stubGlobal('fetch', async () =>
      json({
        user_message: message('question'),
        assistant_message: { ...message('answer'), role: 'assistant', hits },
      }),
    );
    const sent = store().sendChatPrompt('after leaving');
    store().releaseChatHistory();
    await sent;
    expect(store().chatMessages).toHaveLength(20);
    expect(store().chatMessages.at(-1)?.hits).toHaveLength(8);
    expect(store().chatMessages.at(-1)?.has_more_hits).toBe(true);
    expect(store().chatHasOlder).toBe(true);
  });

  it('preserves an immediately created chat when an older list arrives later', async () => {
    let finish!: (res: Response) => void;
    const pending = new Promise<Response>((resolve) => {
      finish = resolve;
    });
    vi.stubGlobal('fetch', (_url: string, init: RequestInit) =>
      init.method === 'POST'
        ? Promise.resolve(json({ session: { id: 'new', title: 'Now' } }))
        : pending,
    );
    const list = store().loadChatSessions();
    await store().createNewChatSession('Now');
    finish(json({ items: [{ id: 'old' }] }));
    await list;
    expect(store().chatSessions.map((item) => item.id)).toEqual(['new', 'old']);
  });

  it('keeps saved conversation rows stable while typing and updates the draft marker', async () => {
    const reads = vi.fn(() => 'Saved thread');
    const saved = {
      id: 's',
      get title() {
        return reads();
      },
      created_at_ms: 0,
      updated_at_ms: 0,
    };
    vi.stubGlobal('fetch', async (url: string) =>
      json(url.includes('/runtime') ? status : { items: [] }),
    );
    render(<ChatView />);
    await screen.findByText('Model loads when needed');
    act(() => useAppStore.setState({ activeChatSessionId: 's', chatSessions: [saved] }));
    const box = screen.getByLabelText('Ask AI prompt');
    fireEvent.change(box, { target: { value: 'a' } });
    const row = screen.getByRole('button', { name: /Saved thread Draft/ });
    expect(row.getAttribute('aria-current')).toBe('true');
    // The heading also references the current title, but the list should not format it again.
    reads.mockClear();
    fireEvent.change(box, { target: { value: 'a much longer draft' } });
    expect(reads.mock.calls.length).toBeLessThanOrEqual(1);
    fireEvent.change(box, { target: { value: '' } });
    expect(screen.queryByRole('button', { name: /Saved thread Draft/ })).toBeNull();
  });

  it('waits for the phone drawer and offers a retry instead of claiming failed history is empty', async () => {
    vi.stubGlobal('innerWidth', 360);
    let loads = 0;
    vi.stubGlobal('fetch', async (url: string) => {
      if (url.includes('/runtime')) return json(status);
      if (url === '/api/chat/sessions') {
        if (++loads === 1) throw new TypeError('Disconnected');
        return json({
          items: [
            { id: 'chat', title: 'Saved on this device', created_at_ms: 1, updated_at_ms: 2 },
          ],
        });
      }
      return json({});
    });
    render(<ChatView />);
    await screen.findByText('Model loads when needed');
    expect(loads).toBe(0);
    const reveal = () =>
      fireEvent.click(screen.getByRole('button', { name: 'Show conversations' }));
    reveal();
    const retry = await screen.findByRole('button', { name: 'Retry conversations' });
    expect(screen.queryByText(/No conversations yet/)).toBeNull();
    fireEvent.click(retry);
    expect(await screen.findByText('Saved on this device')).toBeTruthy();
    fireEvent.keyDown(document, { key: 'Escape' });
    reveal();
    expect(screen.getByText('Saved on this device')).toBeTruthy();
    expect(loads).toBe(2);
  });

  it('times out a stalled history read without abandoning the active thread or accepting a late result', async () => {
    vi.useFakeTimers();
    try {
      const requests: { signal: AbortSignal; finish: (r: Response) => void }[] = [];
      vi.stubGlobal(
        'fetch',
        (_path: string, init: RequestInit) =>
          new Promise<Response>((finish) => requests.push({ signal: init.signal!, finish })),
      );
      useAppStore.setState({ activeChatSessionId: 'original', chatMessages: [message('saved')] });
      const opening = expect(store().selectChatSession('late')).rejects.toThrow(/timed out/i);
      const list = expect(store().loadChatSessions()).rejects.toThrow(/timed out/i);
      await vi.advanceTimersByTimeAsync(15_001);
      await Promise.all([opening, list]);
      expect(requests.every((r) => r.signal.aborted)).toBe(true);
      requests[0].finish(json({ session: { id: 'late' }, messages: [] }));
      requests[1].finish(json({ items: [{ id: 'late' }] }));
      await vi.advanceTimersByTimeAsync(10);
      expect(store().chatOpeningId).toBeNull();
      expect(store().chatSessions).toEqual([]);
      expect(store().activeChatSessionId).toBe('original');
      expect(store().chatMessages[0].id).toBe('saved');
    } finally {
      vi.useRealTimers();
    }
  });

  it('keeps keyboard focus in the mobile conversation drawer and returns it on Escape', async () => {
    vi.stubGlobal('innerWidth', 360);
    vi.stubGlobal('fetch', async (url: string) =>
      json(url.includes('/runtime') ? status : { items: [] }),
    );
    render(<ChatView />);
    const open = screen.getByRole('button', { name: 'Show conversations' });
    expect(open.getAttribute('aria-haspopup')).toBe('dialog');
    fireEvent.click(open);
    const dialog = screen.getByRole('dialog', { name: 'Conversations' });
    expect(dialog.contains(document.activeElement)).toBe(true);
    fireEvent.keyDown(document, { key: 'Tab' });
    expect(dialog.contains(document.activeElement)).toBe(true);
    fireEvent.keyDown(document, { key: 'Escape' });
    expect(document.activeElement).toBe(open);
    await screen.findByText('Model loads when needed');
  });

  it('uses a stable conversation cursor and releases extra pages on exit', async () => {
    const sessions = Array.from({ length: 50 }, (_, i) => ({
      id: `s-${i}`,
      title: `Chat ${i}`,
      created_at_ms: 1,
      updated_at_ms: 50 - i,
    }));
    const old = { ...sessions[0], id: 'older' };
    vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
      if (url === '/api/chat/runtime?compact=true') return json(status);
      expect(new Headers(init?.headers).get('X-Chat-Preview')).toBe('1');
      if (url === '/api/chat/sessions') return json({ items: sessions, has_older: true });
      if (url === '/api/chat/sessions?before_ms=1&before_id=s-49')
        return json({ items: [sessions[0], old], has_older: false });
      throw new Error(url);
    });
    const view = render(<ChatView />);
    await waitFor(() => expect(store().chatSessions).toHaveLength(50));
    await act(async () => {
      await store().loadChatSessions(true);
    });
    expect(store().chatSessions).toHaveLength(51);
    expect(store().olderSessionsBefore).toBeNull();
    const recent = Array.from({ length: 47 }, (_, i) => message(String(i)));
    act(() => useAppStore.setState({ chatMessages: recent }));
    view.unmount();
    expect(store().chatMessages).toHaveLength(20);
    expect(store().chatMessages[0].id).toBe('27');
    expect(store().chatHasOlder).toBe(true);
    expect(store().chatSessions).toHaveLength(50);
    expect(store().olderSessionsBefore?.id).toBe('s-49');
  });

  it('preserves custom limits and face settings when switching to gaming', async () => {
    const post = vi.fn(async (_url: string, _init?: RequestInit) => json({}));
    vi.stubGlobal('fetch', post);
    render(<ResourceControls status={status} />);
    fireEvent.click(screen.getByRole('button', { name: 'Gaming' }));
    await waitFor(() => expect(post).toHaveBeenCalledTimes(1));
    const [url, init] = post.mock.calls[0];
    expect(url).toBe('/api/admin/ai/resources');
    expect(init?.method).toBe('POST');
    expect(JSON.parse(String(init?.body))).toEqual({ mode: 'gaming' });
  });

  it('bounds viewer references and invalidates them on profile reset', () => {
    for (let i = 0; i < 130; i++) {
      decodedUrlSet.add(String(i));
      setCachedDetail(String(i), { id: String(i) } as unknown as AssetDetail);
    }
    expect(decodedUrlSet.size).toBe(64);
    expect(decodedUrlSet.has('0')).toBe(false);
    expect(detailCache.size).toBe(80);
    releasePreviewImages();
    expect(decodedUrlSet.size).toBe(0);
    expect(detailCache.size).toBe(80);
    clearProfileMemory();
    expect(detailCache.size).toBe(0);
    expect(decodedUrlSet.size).toBe(0);
  });

  it('requests new replies once as previews, retains full viewer navigation and loads the rest on demand', async () => {
    const session = { id: 's', title: 'Photos', created_at_ms: 1, updated_at_ms: 1 };
    const hits = Array.from({ length: 60 }, (_, i) => ({
      asset: { id: String(i), title: `Picture ${i}` },
    }));
    const ids = hits.map((h) => h.asset.id);
    let expansions = 0;
    vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
      if (url === '/api/chat/runtime?compact=true') return json(status);
      if (url === '/api/chat/sessions') return json({ items: [session] });
      if (url === '/api/chat/sessions/s/messages') {
        expect(new Headers(init?.headers).get('X-Chat-Preview')).toBe('1');
        return json({
          user_message: message('q'),
          hits: [],
          assistant_message: {
            ...message('a'),
            role: 'assistant',
            hits: hits.slice(0, 8),
            remaining_hit_ids: ids.slice(8),
          },
        });
      }
      if (url === '/api/chat/sessions/s/messages/a/hits') {
        expansions++;
        return json(hits);
      }
      return new Response(null, { status: 204 });
    });
    useAppStore.setState({ chatSessions: [session], activeChatSessionId: 's' });
    const response = await store().sendChatPrompt('Show my photos');
    expect(response.hits).toBe(response.assistant_message.hits);
    const view = render(<ChatView />);
    expect(screen.getAllByRole('button', { name: /Open Picture/ })).toHaveLength(8);
    fireEvent.click(screen.getByRole('button', { name: 'Open Picture 2' }));
    expect(store().lightboxAssetIds).toEqual(ids);
    expect(expansions).toBe(0);
    fireEvent.click(screen.getByRole('button', { name: 'Show all results' }));
    await screen.findByRole('button', { name: 'Open Picture 59' });
    expect(expansions).toBe(1);
    view.unmount();
    expect(store().chatMessages.at(-1)?.remaining_hit_ids).toBeUndefined();
    expect(store().chatMessages.at(-1)?.hits).toHaveLength(8);
    expect(store().chatMessages.at(-1)?.has_more_hits).toBe(true);
  });

  it('fetches a preview of past results and retrieves only the expanded reply', async () => {
    const calls: string[] = [];
    let preview: string | null = null;
    const hits = Array.from({ length: 12 }, (_, i) => ({
      asset: { id: String(i), title: `Photo ${i}` },
    }));
    vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
      calls.push(url);
      if (url === '/api/chat/runtime?compact=true') return json(status);
      if (url === '/api/chat/sessions') return json({ items: [] });
      if (url === '/api/chat/sessions/s') {
        preview = new Headers(init?.headers).get('X-Chat-Preview');
        return json({
          session: { id: 's' },
          messages: [{ ...message('a'), role: 'assistant', hits: hits.slice(0, 8) }],
          more_hits: ['a'],
        });
      }
      if (url === '/api/chat/sessions/s/messages/a/hits') return json(hits);
      throw new Error(url);
    });
    await store().selectChatSession('s');
    render(<ChatView />);
    expect(preview).toBe('1');
    expect(screen.getAllByRole('button', { name: /Open Photo/ })).toHaveLength(8);
    expect(calls.filter((url) => url.endsWith('/hits'))).toHaveLength(0);
    fireEvent.click(screen.getByRole('button', { name: 'Show all results' }));
    fireEvent.click(await screen.findByRole('button', { name: 'Show fewer' }));
    expect(calls.filter((url) => url.endsWith('/hits'))).toEqual([
      '/api/chat/sessions/s/messages/a/hits',
    ]);
    expect(screen.getAllByRole('button', { name: /Open Photo/ })).toHaveLength(8);
  });

  it('opens a saved preview in the full ordered viewer without expanding history', async () => {
    const hits = Array.from({ length: 27 }, (_, i) => ({
      asset: { id: String(i), title: `Result ${i}` },
      timestamp_sec: i === 2 ? 7 : null,
    }));
    const requests: AbortSignal[] = [];
    let finish!: (res: Response) => void;
    const pending = new Promise<Response>((resolve) => {
      finish = resolve;
    });
    vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
      if (url === '/api/chat/runtime?compact=true') return json(status);
      if (url === '/api/chat/sessions') return json({ items: [] });
      if (url === '/api/chat/sessions/s')
        return json({
          session: { id: 's' },
          messages: [{ ...message('a'), role: 'assistant', hits: hits.slice(0, 8) }],
          more_hits: ['a'],
        });
      if (url === '/api/chat/sessions/s/messages/a/hits') {
        requests.push(init!.signal!);
        if (requests.length > 1) return pending;
        return json([...hits.slice(0, 19), hits[18], ...hits.slice(20)]);
      }
      return new Response(null, { status: 204 });
    });
    await store().selectChatSession('s');
    const view = render(<ChatView />);
    expect(requests).toHaveLength(0);
    fireEvent.click(screen.getByRole('button', { name: 'Open Result 2' }));
    await waitFor(() => expect(store().lightboxAssetId).toBe('2'));
    expect(store().lightboxAssetIds).toEqual(
      hits.filter((_, i) => i !== 19).map((h) => h.asset.id),
    );
    expect(store().lightboxInitialTimestampSec).toBe(7);
    expect(store().chatMessages[0].hits).toHaveLength(8);
    expect(screen.getAllByRole('button', { name: /Open Result/ })).toHaveLength(8);
    act(() => store().closeLightbox());
    fireEvent.click(screen.getByRole('button', { name: 'Open Result 0' }));
    await waitFor(() => expect(requests).toHaveLength(2));
    view.unmount();
    expect(requests[1].aborted).toBe(true);
    await act(async () => {
      finish(json(hits));
      await pending;
    });
    expect(store().lightboxAssetId).toBeNull();
  });

  it('drops stale requests from a previous viewer', async () => {
    let finish!: (res: Response) => void;
    const pending = new Promise<Response>((resolve) => {
      finish = resolve;
    });
    vi.stubGlobal('fetch', () => pending);
    const runtime = getRuntime();
    clearProfileMemory();
    finish(json(status));
    await expect(runtime).rejects.toMatchObject({ name: 'AbortError' });
  });

  it('ignores a detection and allows undo even when no other face remains', async () => {
    let ignored = false;
    const face = { id: 'face', person_name: 'Ann', person_id: 'person' };
    vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
      if (url === '/api/assets/photo/faces') return json(ignored ? [] : [face]);
      if (url === '/api/people' || url.startsWith('/api/people?')) return json({ items: [] });
      if (url === '/api/people/history') return json(ignored ? [21, 'Correct face'] : null);
      if (url === '/api/people/person/faces/face/reassign?ignore=true' && init?.method === 'POST') {
        ignored = true;
        return json({ face_id: 'face', person_id: null });
      }
      if (url === '/api/people/undo/21' && init?.method === 'POST') {
        ignored = false;
        return new Response(null, { status: 204 });
      }
      throw new Error(url);
    });
    render(<FaceReview assetId="photo" admin />);
    fireEvent.click(await screen.findByRole('button', { name: /Ann/ }));
    fireEvent.click(screen.getByRole('button', { name: /Ignore/ }));
    const undo = await screen.findByRole('button', { name: /Undo/ });
    expect(screen.queryByRole('button', { name: /Ann/ })).toBeNull();
    fireEvent.click(undo);
    expect(await screen.findByRole('button', { name: /Ann/ })).toBeTruthy();
    expect(ignored).toBe(false);
  });

  it('defers only weak unassigned crops and keeps manual and named detections visible', async () => {
    const side = {
      person_id: null,
      low_quality: true,
      assigned_by: 'auto',
      bbox_x: 0.8,
      bbox_y: 0.1,
      bbox_w: 0.12,
      bbox_h: 0.12,
    };
    vi.stubGlobal('fetch', async (url: string) => {
      if (url === '/api/assets/photo/faces')
        return json([
          { ...side, id: 'unknown' },
          { ...side, id: 'corrected', assigned_by: 'manual', bbox_x: 0.05 },
          { ...side, id: 'identified', person_name: 'Alex', person_id: 'alex' },
        ]);
      if (url === '/api/people/history') return json(null);
      if (url.startsWith('/api/people?')) return json({ items: [] });
      throw new Error(url);
    });
    const { container } = render(<FaceReview assetId="photo" admin />);
    const toggle = await screen.findByRole('button', { name: 'Show 1 possible face' });
    expect(toggle.getAttribute('aria-expanded')).toBe('false');
    expect(screen.getByRole('button', { name: /Alex/ })).toBeTruthy();
    expect(screen.getByRole('button', { name: /Unassigned · top left/ })).toBeTruthy();
    const crop = () => container.querySelector('img[src*="/faces/unknown/"]');
    expect(crop()).toBeNull();
    fireEvent.click(toggle);
    expect(crop()).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: /Unassigned · top right/ }));
    expect(screen.getByRole('button', { name: /Ignore/ })).toBeTruthy();
    fireEvent.click(toggle);
    expect(crop()).toBeNull();
    fireEvent.click(toggle);
    expect(screen.queryByRole('button', { name: /Ignore/ })).toBeNull();
  });

  it('lets a viewer expand possible faces without exposing correction actions', async () => {
    vi.stubGlobal('fetch', async () =>
      json([{ id: 'unknown', person_id: null, low_quality: true }]),
    );
    render(<FaceReview assetId="photo" admin={false} />);
    fireEvent.click(await screen.findByRole('button', { name: 'Show 1 possible face' }));
    expect(screen.getByText('Unassigned')).toBeTruthy();
    expect(screen.queryByRole('button', { name: /Edit|Ignore/ })).toBeNull();
  });

  it('offers an existing person before making a duplicate name', async () => {
    const changes: unknown[] = [];
    vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
      if (url === '/api/assets/photo/faces') return json([{ id: 'face', person_id: null }]);
      if (url === '/api/people' || url.startsWith('/api/people?'))
        return json({ items: [{ id: 'ann', name: 'Ann', face_count: 7 }] });
      if (url === '/api/people/history') return json(null);
      if (url.startsWith('/api/people/unassigned/faces/face/reassign')) {
        changes.push(JSON.parse(String(init?.body)));
        return json({ face_id: 'face', person_id: 'ann' });
      }
      throw new Error(url);
    });
    render(<FaceReview assetId="photo" admin />);
    fireEvent.click(await screen.findByRole('button', { name: /Unassigned/ }));
    fireEvent.change(screen.getByLabelText('New person’s name'), { target: { value: ' ann ' } });
    fireEvent.click(await screen.findByRole('button', { name: /Move to Ann/ }));
    await waitFor(() => expect(changes).toEqual([{ target_person_id: 'ann' }]));
  });

  it('recognizes equivalent accents and spacing without exposing or assigning hidden matches', async () => {
    const requests: URL[] = [];
    const writes: string[] = [];
    vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
      if (init?.method && init.method !== 'GET') writes.push(url);
      if (url === '/api/assets/photo/faces') return json([{ id: 'face', person_id: null }]);
      if (url === '/api/people/history') return json(null);
      if (url.startsWith('/api/people?')) {
        const params = new URL(url, 'http://localhost');
        requests.push(params);
        const hiddenMatch = {
          id: 'hidden',
          name: 'Đức Anh',
          is_hidden: true,
          face_count: 20,
          cover_face_id: 'private',
        };
        const match = { id: 'visible', name: 'Đức Anh', face_count: 7 };
        return json(
          params.searchParams.get('cursor')
            ? { items: [match] }
            : { items: [hiddenMatch], next_cursor: 'next-page' },
        );
      }
      throw new Error(url);
    });
    render(<FaceReview assetId="photo" admin />);
    fireEvent.click(await screen.findByRole('button', { name: /Unassigned/ }));
    fireEvent.change(screen.getByLabelText('New person’s name'), {
      target: { value: '  ĐỨC  Anh '.normalize('NFD') },
    });
    expect(await screen.findByText(/A hidden profile has this name/)).toBeTruthy();
    expect(screen.queryByRole('button', { name: /Move to/ })).toBeNull();
    expect(document.querySelector('img[src*="private"]')).toBeNull();
    expect(requests[0].searchParams.get('include_hidden')).toBe('true');
    fireEvent.click(screen.getByRole('button', { name: 'More people with this name' }));
    expect(await screen.findByRole('button', { name: /Move to Đức Anh/ })).toBeTruthy();
    expect(
      screen.getByRole('button', { name: 'Create a different person with this name' }),
    ).toBeTruthy();
    expect(writes).toEqual([]);
  });

  it('leaves named and pinned identities unticked even with perfect similarity', async () => {
    vi.stubGlobal('fetch', async (url: string) => {
      if (url === '/api/people/history') return json(null);
      if (url === '/api/people/merge-suggestions')
        return json({
          items: [
            { id: 'b', name: 'ANA', face_count: 4 },
            { id: 'c', is_pinned: true, face_count: 3 },
          ].map((merge) => ({
            keep: { id: 'a', name: 'Ana', face_count: 8 },
            merge,
            similarity: 1,
            confidence: 1,
          })),
        });
      throw new Error(url);
    });
    render(<MergeSuggestionsPanel />);
    expect(await screen.findByText('Compare one pair at a time')).toBeTruthy();
    expect(screen.queryByRole('button', { name: /Merge all ticked/ })).toBeNull();
  });

  it('saves a reviewed selection as a single undoable batch', async () => {
    const writes: unknown[] = [];
    const person = (id: string, face_count: number) => ({
      id,
      name: id.length > 1 ? id : null,
      face_count,
      updated_at_ms: face_count,
    });
    vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
      if (url === '/api/people/history') return json(null);
      if (url === '/api/people/merge-suggestions')
        return json({
          items: [
            { keep: person('Ann', 8), merge: person('b', 4), confidence: 1, similarity: 0.91 },
            { keep: person('Lee', 7), merge: person('d', 3), confidence: 0.9, similarity: 0.83 },
          ],
        });
      if (url === '/api/people/merge-batch') {
        writes.push(JSON.parse(String(init?.body)));
        return json({ merged: 2, people: [person('Ann', 12), person('Lee', 10)] });
      }
      throw new Error(url);
    });
    render(<MergeSuggestionsPanel />);
    fireEvent.click(await screen.findByRole('button', { name: /Merge all ticked/ }));
    expect(writes).toHaveLength(0);
    const prompt = useFeedback.getState().confirm!;
    expect(prompt.message).toContain('Undo restores the whole batch');
    await act(async () => {
      useFeedback.getState().answer(true);
    });
    await waitFor(() =>
      expect(writes).toEqual([
        {
          groups: [
            ['Ann', ['b']],
            ['Lee', ['d']],
          ],
          expected_versions: { Ann: 8, b: 4, Lee: 7, d: 3 },
        },
      ]),
    );
    useFeedback.getState().clearAll();
  });

  it('offers manual review for uncertain matches and lets the user retry skipped groups', async () => {
    const review = vi.fn();
    const people = ['a', 'b'].map(
      (id) => ({ id, name: id, face_count: 3, updated_at_ms: 4 }) as PersonSummary,
    );
    const requests: string[] = [];
    vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
      if (url !== '/api/people/rebuild') throw new Error(url);
      requests.push(init?.method ?? 'GET');
      return json(requests.length === 1 ? [] : [['a', ['b']]]);
    });
    render(<RebuildPeople items={people} onReview={review} />);
    fireEvent.click(screen.getByText('Repair existing groups'));
    fireEvent.click(screen.getByRole('button', { name: 'Preview changes' }));
    expect(await screen.findByText(/No groups meet the repair threshold/)).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Review possible matches' }));
    expect(review).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole('button', { name: 'Preview again' }));
    fireEvent.click(await screen.findByRole('button', { name: 'Skip' }));
    expect(screen.getByText(/No groups selected/)).toBeTruthy();
    expect(screen.queryByRole('button', { name: /Apply/ })).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Preview again' }));
    expect(await screen.findByRole('button', { name: 'Apply 1 group' })).toBeTruthy();
    expect(requests).toEqual(['GET', 'GET', 'GET']);
  });

  it('loads repair portraits in batches and never applies skipped or unseen groups', async () => {
    const groups = Array.from(
      { length: 27 },
      (_, i) => [`keep-${i}`, [`other-${i}`]] as [string, string[]],
    );
    const reads: string[][] = [];
    const posted: { groups: typeof groups; expected_versions: Record<string, number> }[] = [];
    vi.stubGlobal('fetch', async (path: string, init?: RequestInit) => {
      const url = new URL(path, 'https://example.test');
      if (url.pathname === '/api/people/rebuild') {
        if (init?.method === 'POST') {
          posted.push(JSON.parse(String(init.body)));
          return json(23);
        }
        return json(groups);
      }
      if (url.pathname === '/api/people') {
        const ids = url.searchParams.get('ids')!.split(',');
        reads.push(ids);
        return json({
          items: ids.map((id) => ({
            id,
            name: id,
            cover_face_id: 'face-' + id,
            face_count: 3,
            updated_at_ms: reads.length,
          })),
        });
      }
      throw new Error(path);
    });
    const { container } = render(<RebuildPeople items={[]} onReview={vi.fn()} />);
    fireEvent.click(screen.getByText('Repair existing groups'));
    fireEvent.click(screen.getByRole('button', { name: 'Preview changes' }));
    await screen.findByRole('button', { name: 'Apply 12 groups' });
    expect(document.activeElement).toBe(container.querySelector('.repair-group'));
    expect(reads.map((ids) => ids.length)).toEqual([24]);
    expect(container.querySelectorAll('.repair-cover img')).toHaveLength(24);
    expect(screen.getAllByText('Keep', { selector: 'summary strong' })).toHaveLength(12);
    fireEvent.click(screen.getAllByRole('button', { name: 'Skip' })[0]);
    fireEvent.click(screen.getByRole('button', { name: 'Show 12 more groups' }));
    const apply = await screen.findByRole('button', { name: 'Apply 23 groups' });
    expect(document.activeElement).toBe(container.querySelectorAll('.repair-group')[11]);
    expect(reads.map((ids) => ids.length)).toEqual([24, 24]);
    expect(screen.getByRole('button', { name: 'Show 3 more groups' })).toBeTruthy();
    expect(posted).toHaveLength(0);
    fireEvent.click(apply);
    await waitFor(() => expect(posted).toHaveLength(1));
    expect(posted[0].groups).toEqual(groups.slice(1, 24));
    const versions = posted[0].expected_versions;
    expect(Object.keys(versions)).toHaveLength(46);
    expect(versions['keep-1']).toBe(1);
    expect(versions['other-23']).toBe(2);
    expect(versions['keep-0']).toBeUndefined();
    expect(versions['keep-24']).toBeUndefined();
  });

  it('only applies selected groups and keeps the revisions shown before a grid refresh', async () => {
    const selected: unknown[] = [];
    vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
      if (url !== '/api/people/rebuild') throw new Error(url);
      if (init?.method === 'POST') {
        selected.push(JSON.parse(String(init.body)));
        return json(1);
      }
      return json([
        ['a', ['b']],
        ['c', ['d']],
      ]);
    });
    const people = ['a', 'b', 'c', 'd'].map(
      (id, i) => ({ id, name: id, face_count: 4, updated_at_ms: i + 1 }) as PersonSummary,
    );
    const { rerender } = render(<RebuildPeople items={people} onReview={vi.fn()} />);
    fireEvent.click(screen.getByText('Repair existing groups'));
    fireEvent.click(screen.getByRole('button', { name: 'Preview changes' }));
    fireEvent.click((await screen.findAllByRole('button', { name: 'Skip' }))[0]);
    expect(selected).toHaveLength(0);
    rerender(
      <RebuildPeople items={people.map((p) => ({ ...p, updated_at_ms: 10 }))} onReview={vi.fn()} />,
    );
    fireEvent.click(screen.getByRole('button', { name: /Apply 1 group/ }));
    await waitFor(() =>
      expect(selected).toEqual([
        {
          groups: [['c', ['d']]],
          expected_versions: { c: 3, d: 4 },
        },
      ]),
    );
  });
});
