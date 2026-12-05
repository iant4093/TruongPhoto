import React, { useEffect, useMemo, useState } from 'react';
import { Users } from 'lucide-react';
import { getMergeSuggestions } from '../../lib/api';
import { plural } from '../../lib/format';
import { useAppStore } from '../../store/useAppStore';
import type { PersonMergeSuggestion, PersonSummary } from '../../types/api';
import { EmptyState } from '../ui';
import { type MatchResult, PersonMatchCard } from './PeopleView';

/** Cards shown at first; more are added with "Show more". */
const PAGE_SIZE = 12;
/** The server returns at most this many pairs at a time (more may be waiting). */
const SERVER_PAGE = 400;

export interface MatchGroup {
  keep: PersonSummary;
  candidates: PersonMergeSuggestion[];
}

/**
 * One card per person: every group that may be them. Each look-alike appears once (under its
 * strongest match), and cards for named and larger people come first.
 */
export function groupSuggestions(items: PersonMergeSuggestion[]): MatchGroup[] {
  const groups = new Map<string, MatchGroup>();
  const placed = new Set<string>();
  const sorted = [...items].sort((a, b) => b.similarity - a.similarity);
  for (const s of sorted) {
    if (!s?.keep?.id || !s?.merge?.id || placed.has(s.merge.id)) continue;
    placed.add(s.merge.id);
    const group = groups.get(s.keep.id) ?? { keep: s.keep, candidates: [] };
    group.candidates.push(s);
    groups.set(s.keep.id, group);
  }
  return [...groups.values()]
    .sort(
      (a, b) =>
        Number(Boolean(b.keep.name)) - Number(Boolean(a.keep.name)) ||
        b.keep.face_count - a.keep.face_count,
    );
}

/** "Same person?": one card per person with every group that may be them. */
export const MergeSuggestionsPanel: React.FC = () => {
  const bumpLibraryRevision = useAppStore((s) => s.bumpLibraryRevision);
  const [items, setItems] = useState<PersonMergeSuggestion[]>([]);
  const [loading, setLoading] = useState(true);
  const [hidden, setHidden] = useState<Set<string>>(new Set());
  const [visibleCount, setVisibleCount] = useState(PAGE_SIZE);
  const [round, setRound] = useState(0);
  const [wasFull, setWasFull] = useState(false);

  // Loaded once per visit: answering a card removes it in place instead of reloading, so the
  // rest of the list doesn't jump around while you work through it.
  useEffect(() => {
    let cancelled = false;
    getMergeSuggestions()
      .then((res) => {
        if (cancelled) return;
        const list = Array.isArray(res?.items) ? res.items : [];
        setItems(list);
        setWasFull(list.length >= SERVER_PAGE);
      })
      .catch(() => {
        if (!cancelled) setItems([]);
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [round]);

  // Everything shown has been answered but the server held more back: fetch the next batch.
  useEffect(() => {
    if (!loading && wasFull && items.length === 0) {
      setWasFull(false);
      setLoading(true);
      setRound((r) => r + 1);
    }
  }, [items.length, loading, wasFull]);

  const groups = useMemo(
    () => groupSuggestions(items).filter((g) => !hidden.has(g.keep.id)),
    [items, hidden],
  );

  const handleDone = (keepId: string, result: MatchResult) => {
    const gone = new Set(result.merged);
    const answered = new Set([...result.merged, ...result.dismissed]);
    setItems((prev) =>
      prev.filter(
        (s) =>
          !gone.has(s.keep.id) &&
          !gone.has(s.merge.id) &&
          !(s.keep.id === keepId && answered.has(s.merge.id)) &&
          !(s.merge.id === keepId && answered.has(s.keep.id)),
      ),
    );
    setHidden((prev) => new Set(prev).add(keepId));
    if (result.merged.length > 0) bumpLibraryRevision();
  };

  if (loading) {
    return (
      <div className="view-loading" role="status">
        Looking for people who appear twice…
      </div>
    );
  }
  if (groups.length === 0) {
    return (
      <EmptyState
        icon={<Users size={28} strokeWidth={1.3} />}
        title="Nothing to check"
        description="People who are clearly the same are merged automatically. Others that might be the same appear here."
      />
    );
  }

  return (
    <section className="merge-suggestions" aria-label="Suggested merges">
      <div className="merge-suggestions-head">
        <div>
          <strong>Same person?</strong>
          <span className="merge-suggestions-sub">
            {plural(groups.length, 'person', 'people')} may also appear under other groups. Likely
            matches are ticked; unticked groups won&apos;t be suggested again. Nothing is deleted.
          </span>
        </div>
      </div>
      <div className="match-card-list">
        {groups.slice(0, visibleCount).map((g) => (
          <PersonMatchCard
            key={`${g.keep.id}:${g.candidates.map((c) => c.merge.id).join(',')}`}
            keep={g.keep}
            candidates={g.candidates}
            onDone={(result) => handleDone(g.keep.id, result)}
            onLater={() => setHidden((prev) => new Set(prev).add(g.keep.id))}
          />
        ))}
      </div>
      {groups.length > visibleCount && (
        <button
          type="button"
          className="button"
          style={{ marginTop: 12 }}
          onClick={() => setVisibleCount((n) => n + PAGE_SIZE)}
        >
          Show more
        </button>
      )}
    </section>
  );
};
