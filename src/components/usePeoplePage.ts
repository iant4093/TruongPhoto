import { useCallback, useEffect, useRef, useState } from 'react';
import { listPeople } from '../lib/api';
import type { PersonSummary } from '../types/api';
import { useAppStore } from '../store/useAppStore';

export const PEOPLE_PAGE_SIZE = 48;

/** Small profile pickers never download the entire People directory. */
export function usePeoplePage(active: boolean, raw: string, exact = false) {
  const revision = useAppStore((s) => s.libraryRevision);
  const request = useRef<AbortController | null>(null);
  const [page, setPage] = useState<{
    key: string;
    items: PersonSummary[];
    cursor?: string | null;
  }>();
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState(false);
  const q = raw.trim();
  const key = JSON.stringify([q, exact, revision]);
  const load = useCallback(
    async (cursor?: string) => {
      request.current?.abort();
      const controller = new AbortController();
      request.current = controller;
      const { signal } = controller;
      setBusy(true);
      setFailed(false);
      try {
        const res = await listPeople({
          limit: PEOPLE_PAGE_SIZE,
          q,
          section: exact ? 'exact' : 'all',
          ...(exact && { include_hidden: true }),
          cursor,
          signal,
        });
        if (signal.aborted) return;
        setPage((prev) => {
          const map = new Map(cursor && prev?.key === key ? prev.items.map((p) => [p.id, p]) : []);
          for (const item of res.items ?? []) map.set(item.id, item);
          return { key, items: [...map.values()], cursor: res.next_cursor };
        });
      } catch {
        if (!signal.aborted) setFailed(true);
      } finally {
        if (!signal.aborted) setBusy(false);
      }
    },
    [key, exact, q],
  );
  useEffect(() => {
    if (!active) {
      setPage(undefined);
      setBusy(false);
      setFailed(false);
      return;
    }
    setFailed(false);
    const timeout = window.setTimeout(() => void load(), q ? 160 : 0);
    return () => {
      request.current?.abort();
      window.clearTimeout(timeout);
    };
  }, [active, q, load]);
  const current = page?.key === key && active ? page : undefined;
  return {
    people: current?.items,
    failed,
    busy,
    more: !!current?.cursor,
    loadMore: () => void load(current?.cursor ?? undefined),
    retry: () => void load(current?.cursor ?? undefined),
  };
}
