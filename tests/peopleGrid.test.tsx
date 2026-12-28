// @vitest-environment jsdom
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  PeopleView,
  peopleGridColumns,
  reuseUnchangedPeople,
} from '../src/components/views/PeopleView';
import { useFeedback } from '../src/store/feedback';
import { useAppStore } from '../src/store/useAppStore';
import type { PersonSummary, UserPublic } from '../src/types/api';

// Each person card calls `plural` once for its face count, so its calls count card renders.
const counter = vi.hoisted(() => ({ plural: 0 }));
vi.mock('../src/lib/format', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../src/lib/format')>();
  return {
    ...actual,
    plural: (...args: Parameters<typeof actual.plural>) => {
      counter.plural += 1;
      return actual.plural(...args);
    },
  };
});

const admin: UserPublic = {
  id: 'u-admin',
  username: 'ian',
  display_name: 'Ian',
  role: 'admin',
  avatar_color: '#4a4a4a',
};

const person = (i: number): PersonSummary => ({
  id: `p-${i}`,
  name: `Person ${i}`,
  is_hidden: false,
  is_pinned: false,
  cover_face_id: null,
  face_count: 10 + i,
  created_at_ms: 1700000000000,
  updated_at_ms: 1700000000000,
});

function jsonResponse(body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status: 200,
    headers: { 'Content-Type': 'application/json' },
  });
}

beforeEach(() => {
  useAppStore.getState().resetForTest();
});

afterEach(() => {
  useAppStore.getState().resetForTest();
  vi.unstubAllGlobals();
});

describe('reuseUnchangedPeople', () => {
  it('keeps unchanged people (and the whole list when nothing changed)', () => {
    const prev = [person(1), person(2)];
    expect(reuseUnchangedPeople(prev, [person(1), person(2)])).toBe(prev);

    const renamed = { ...person(2), name: 'Bob' };
    const next = reuseUnchangedPeople(prev, [person(1), renamed, person(3)]);
    expect(next[0]).toBe(prev[0]);
    expect(next[1]).toBe(renamed);
    expect(next.map((p) => p.id)).toEqual(['p-1', 'p-2', 'p-3']);

    // Same people in a new order is a new list.
    const reordered = reuseUnchangedPeople(prev, [person(2), person(1)]);
    expect(reordered).not.toBe(prev);
    expect(reordered[0]).toBe(prev[1]);
  });
});

describe('peopleGridColumns', () => {
  it('fits as many cards across as the stylesheet would', () => {
    expect(peopleGridColumns(960, false)).toBe(5);
    expect(peopleGridColumns(181, false)).toBe(1);
    expect(peopleGridColumns(0, false)).toBe(1);
    expect(peopleGridColumns(400, true)).toBe(2);
  });
});

describe('People grid', () => {
  it('groups matching versions on a profile and cancels superseded layout requests', async () => {
    const queries: URL[] = [];
    const placeholderCalls: AbortSignal[] = [];
    vi.stubGlobal('fetch', async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = new URL(String(input), 'http://localhost');
      if (url.pathname === '/api/people') return jsonResponse({ items: [person(1)] });
      if (url.pathname === '/api/assets/layout') {
        queries.push(url);
        const ids = url.searchParams.get('collapse_stacks') === 'true' ? ['a'] : ['b', 'a'];
        return jsonResponse({
          ids,
          total_count: ids.length,
          ids_fingerprint: ids.join('-'),
          aspect_ratios: ids.map(() => 1),
          capture_at_ms: ids.map((_, i) => 2 - i),
          kinds: ids.map(() => 0),
          kind_names: ['photo'],
          stack_counts: ids.map(() => 2),
          flags: ids.map(() => 8), // ThumbHash is available, fetched after layout
          titles: {},
          durations_ms: {},
          thumb_versions: ids.map(() => 1),
        });
      }
      if (url.pathname === '/api/assets/layout/placeholders') {
        if (!init?.signal) throw new Error('Placeholders need cancellation');
        placeholderCalls.push(init.signal);
        return new Promise<Response>((_, reject) =>
          init.signal!.addEventListener(
            'abort',
            () => reject(new DOMException('Cancelled', 'AbortError')),
            { once: true },
          ),
        );
      }
      return jsonResponse({ items: [] });
    });
    useAppStore.setState({ initialized: true, authenticated: true, user: admin });
    render(<PeopleView />);
    const personButton = await screen.findByRole('button', { name: 'Person 1' });
    expect(personButton.tagName).toBe('BUTTON');
    expect(personButton.querySelector('button, input')).toBeNull();
    fireEvent.click(personButton);
    await screen.findByText(/11 faces · 1 shown/);
    const toggle = screen.getByRole('checkbox', { name: 'Show all matching versions' });
    expect((toggle as HTMLInputElement).checked).toBe(false);
    expect(placeholderCalls).toHaveLength(1);
    fireEvent.click(toggle);
    await screen.findByText(/11 faces · 2 shown/);
    expect(queries.map((u) => u.searchParams.get('person_id'))).toEqual(['p-1', 'p-1']);
    expect(queries.map((u) => u.searchParams.get('collapse_stacks'))).toEqual(['true', 'false']);
    expect(placeholderCalls.map((s) => s.aborted)).toEqual([true, false]);
    fireEvent.click(screen.getByRole('button', { name: 'Back to People' }));
    expect(placeholderCalls.map((s) => s.aborted)).toEqual([true, true]);
  });

  it('uses a compact cached match count without requesting the full review', async () => {
    const queries: string[] = [];
    vi.stubGlobal('fetch', async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.startsWith('/api/people/merge-suggestions')) {
        queries.push(url);
        return jsonResponse({ match_count: 3, items: [] });
      }
      if (url.startsWith('/api/people')) return jsonResponse({ items: [person(1)] });
      return jsonResponse({});
    });
    useAppStore.setState({ initialized: true, authenticated: true, user: admin });
    render(<PeopleView />);
    await screen.findByText('3 matches to check');
    expect(queries).toEqual(['/api/people/merge-suggestions?cached_only=true&count_only=true']);
  });

  it.each(['cancel', 'separate', 'merge'])(
    'resolves ambiguous names only by explicit choice (%s)',
    async (choice) => {
      const source = person(1);
      const target = { ...person(2), name: 'Alex', is_hidden: true };
      const other = { ...person(3), name: 'ALEX', is_pinned: true };
      const writes: { url: string; body: unknown }[] = [];
      vi.stubGlobal('fetch', async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        if (init?.body) {
          writes.push({ url, body: JSON.parse(String(init.body)) });
          if (url === '/api/people/merge')
            return jsonResponse({ person: target, merged_faces: 11, merged_ids: [source.id] });
          return jsonResponse({ ...source, name: 'Alex' });
        }
        if (url.includes('section=exact')) {
          expect(url).toContain('include_hidden=true');
          return jsonResponse({ items: [other, target] });
        }
        if (url.startsWith('/api/people?')) return jsonResponse({ items: [source] });
        return jsonResponse({ items: [] });
      });
      useAppStore.setState({ initialized: true, authenticated: true, user: admin });
      render(<PeopleView />);
      fireEvent.click(await screen.findByRole('button', { name: 'Rename' }));
      fireEvent.change(screen.getByLabelText('Rename Person 1'), { target: { value: 'Alex' } });
      fireEvent.click(screen.getByRole('button', { name: 'Save name' }));
      await screen.findByRole('dialog', { name: 'Who is Alex?' });
      const merge = screen.getByRole('button', {
        name: 'Merge into selected',
      }) as HTMLButtonElement;
      expect(merge.disabled).toBe(true);
      expect(screen.getAllByRole('radio')).toHaveLength(2);
      expect(writes).toEqual([]);
      if (choice === 'cancel') {
        fireEvent.keyDown(document, { key: 'Escape' });
        await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
        expect(writes).toEqual([]);
      } else if (choice === 'separate') {
        fireEvent.click(screen.getByRole('button', { name: 'Keep separate' }));
        await waitFor(() =>
          expect(writes).toEqual([{ url: '/api/people/p-1', body: { name: 'Alex' } }]),
        );
      } else {
        fireEvent.click(screen.getByRole('radio', { name: /Hidden/ }));
        expect(screen.getByText(/combined profile will stay hidden/)).toBeTruthy();
        fireEvent.click(merge);
        await waitFor(() => expect(writes).toHaveLength(1));
        expect(writes[0]).toEqual({
          url: '/api/people/merge',
          body: {
            source_person_ids: ['p-1'],
            target_person_id: 'p-2',
            expected_versions: { 'p-1': source.updated_at_ms, 'p-2': target.updated_at_ms },
          },
        });
      }
    },
  );

  it('does not offer clustering for a failed list and retries the failed page in place', async () => {
    const pages: string[] = [];
    vi.stubGlobal('fetch', async (input: RequestInfo | URL) => {
      const url = new URL(String(input), 'https://example.test');
      if (url.pathname !== '/api/people') return jsonResponse({ items: [] });
      const next = url.searchParams.get('cursor');
      pages.push(next ?? 'first');
      if (pages.length === 1 || pages.length === 3)
        return new Response('Photos are temporarily unavailable', { status: 503 });
      return jsonResponse(
        next ? { items: [person(1), person(2)] } : { items: [person(1)], next_cursor: 'more' },
      );
    });
    useAppStore.setState({ initialized: true, authenticated: true, user: admin });
    render(<PeopleView />);
    expect((await screen.findByRole('alert')).textContent).toContain('temporarily unavailable');
    expect(screen.queryByText('No people clustered yet')).toBeNull();
    expect(screen.queryByRole('button', { name: 'Run Face Clustering' })).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    fireEvent.click(await screen.findByRole('button', { name: 'Show more people' }));
    await screen.findByRole('alert');
    expect(screen.getByRole('button', { name: 'Person 1' })).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    await screen.findByRole('button', { name: 'Person 2' });
    expect(screen.getAllByRole('button', { name: 'Person 1' })).toHaveLength(1);
    expect(pages).toEqual(['first', 'first', 'more', 'more']);
  });

  it('shows the names to keep, lets the user cancel, and clears stale merge selections', async () => {
    const posts: unknown[] = [];
    vi.stubGlobal('fetch', async (input: RequestInfo | URL, init: RequestInit = {}) => {
      const url = new URL(String(input), 'https://example.test');
      if (url.pathname === '/api/people/merge') {
        posts.push(JSON.parse(String(init.body)));
        return new Response('A selected profile changed.', { status: 409 });
      }
      return jsonResponse({
        items: url.pathname === '/api/people' ? [person(1), person(2), person(3)] : [],
      });
    });
    useAppStore.setState({ initialized: true, authenticated: true, user: admin });
    render(<PeopleView />);
    await screen.findByRole('button', { name: 'Person 1' });
    fireEvent.click(screen.getByRole('button', { name: 'Merge people' }));
    fireEvent.click(await screen.findByRole('button', { name: 'Person 1' }));
    fireEvent.click(screen.getByRole('button', { name: 'Person 2' }));
    fireEvent.click(screen.getByRole('button', { name: 'Person 3' }));
    fireEvent.click(screen.getByRole('button', { name: /Remove Person 3 from selection/ }));
    const keep = screen.getByRole('radio', { name: /Keep Person 2/ }) as HTMLInputElement;
    const reveal = vi.fn();
    Object.defineProperty(keep.closest('.merge-choice'), 'scrollIntoView', { value: reveal });
    fireEvent.click(keep);
    expect(keep.checked).toBe(true);
    expect(reveal).toHaveBeenCalledWith({ block: 'nearest', inline: 'nearest' });
    fireEvent.click(screen.getByRole('button', { name: 'Merge Selected' }));
    expect(useFeedback.getState().confirm?.message).toContain('“Person 2”');
    await act(async () => useFeedback.getState().answer(false));
    expect(posts).toEqual([]);
    expect(keep.checked).toBe(true);
    fireEvent.click(screen.getByRole('button', { name: 'Merge Selected' }));
    await act(async () => useFeedback.getState().answer(true));
    await waitFor(() => expect(screen.queryByRole('radio')).toBeNull());
    expect(posts).toEqual([
      {
        source_person_ids: ['p-1'],
        target_person_id: 'p-2',
        expected_versions: { 'p-1': person(1).updated_at_ms, 'p-2': person(2).updated_at_ms },
      },
    ]);
  });

  it('refreshes all expanded pages together after a change in the library', async () => {
    let revised = false;
    const limits: string[] = [];
    vi.stubGlobal('fetch', async (input: RequestInfo | URL) => {
      const url = new URL(String(input), 'https://example.test');
      if (url.pathname !== '/api/people') return jsonResponse({ items: [] });
      const after = url.searchParams.get('cursor');
      const limit = Number(url.searchParams.get('limit'));
      if (revised) limits.push(String(limit));
      if (after) return jsonResponse({ items: [person(101)] });
      const rows = Array.from({ length: 100 }, (_, i) => person(i));
      if (limit > 100)
        return jsonResponse({ items: [{ ...person(101), name: 'Updated' }, ...rows] });
      return jsonResponse({ items: rows, next_cursor: 'next' });
    });
    useAppStore.setState({ initialized: true, authenticated: true, user: admin });
    render(<PeopleView />);
    fireEvent.click(await screen.findByRole('button', { name: 'Show more people' }));
    await screen.findByText('101 people visible in your allowed folders');
    revised = true;
    act(() => useAppStore.getState().bumpLibraryRevision());
    await screen.findByText('Updated');
    expect(limits).toEqual(['101']);
    expect(screen.getAllByText('Person 1')).toHaveLength(1);
    expect(screen.queryByRole('button', { name: 'Show more people' })).toBeNull();
  });

  it('redraws only the card being renamed while typing its new name', async () => {
    const people = Array.from({ length: 40 }, (_, i) => person(i));
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input);
        if (url.startsWith('/api/people/merge-suggestions')) return jsonResponse({ items: [] });
        if (url.startsWith('/api/people')) return jsonResponse({ items: people });
        return jsonResponse({});
      }),
    );
    useAppStore.setState({ initialized: true, authenticated: true, user: admin });
    render(<PeopleView />);
    await screen.findByText('Person 39');

    fireEvent.click(screen.getAllByRole('button', { name: 'Rename' })[5]);
    const input = screen.getByLabelText('Rename Person 5') as HTMLInputElement;
    expect(input.value).toBe('Person 5');

    counter.plural = 0;
    await act(async () => {
      fireEvent.change(input, { target: { value: 'Robin' } });
    });
    expect(input.value).toBe('Robin');
    // The header's count and the one card, not all 40 cards.
    expect(counter.plural).toBeLessThan(5);

    // Escape still cancels the rename.
    fireEvent.keyDown(input, { key: 'Escape' });
    expect(screen.queryByLabelText('Rename Person 5')).toBeNull();
    expect(screen.getByText('Person 5')).toBeTruthy();
  });

  it('draws only the first rows of a very large grid, not every card', async () => {
    const people = Array.from({ length: 3000 }, (_, i) => person(i));
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input);
        if (url.startsWith('/api/people/merge-suggestions')) return jsonResponse({ items: [] });
        if (url.startsWith('/api/people')) return jsonResponse({ items: people });
        return jsonResponse({});
      }),
    );
    useAppStore.setState({ initialized: true, authenticated: true, user: admin });
    const { container } = render(<PeopleView />);
    await screen.findByText('Person 0');
    const cards = container.querySelectorAll('.person-card').length;
    expect(cards).toBeGreaterThan(0);
    expect(cards).toBeLessThanOrEqual(100);
    // No "Show more" paging: the whole list scrolls.
    expect(screen.queryByText(/Show more/)).toBeNull();
  });
});
