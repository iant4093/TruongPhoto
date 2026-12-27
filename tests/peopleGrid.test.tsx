// @vitest-environment jsdom
import { act, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  PeopleView,
  peopleGridColumns,
  reuseUnchangedPeople,
} from '../src/components/views/PeopleView';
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
