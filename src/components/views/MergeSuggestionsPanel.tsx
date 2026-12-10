import React, { useEffect, useMemo, useState } from "react";
import { GitMerge, Users } from "lucide-react";
import { getMergeSuggestions, mergePeople } from "../../lib/api";
import {
  confirmAction,
  notifyError,
  notifySuccess,
} from "../../store/feedback";
import { plural } from "../../lib/format";
import { useAppStore } from "../../store/useAppStore";
import type { PersonMergeSuggestion, PersonSummary } from "../../types/api";
import { EmptyState } from "../ui";
import { defaultTicked, type MatchResult, PersonMatchCard } from "./PeopleView";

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
  return [...groups.values()].sort(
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
  // Something was merged or answered since the last fetch (only then can a new fetch differ).
  const [answeredSinceFetch, setAnsweredSinceFetch] = useState(false);
  // Ticks changed by hand, per card (cards not in here use the likely matches).
  const [tickEdits, setTickEdits] = useState<Map<string, Set<string>>>(
    new Map(),
  );
  const [bulk, setBulk] = useState<{ done: number; total: number } | null>(
    null,
  );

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
        setAnsweredSinceFetch(false);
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

  const groups = useMemo(
    () => groupSuggestions(items).filter((g) => !hidden.has(g.keep.id)),
    [items, hidden],
  );

  // No cards left to show but the server held more back: fetch the next batch (cards put off
  // with "Later" stay hidden, so only after something was answered).
  useEffect(() => {
    if (!loading && wasFull && answeredSinceFetch && groups.length === 0) {
      setWasFull(false);
      setLoading(true);
      setRound((r) => r + 1);
    }
  }, [groups.length, loading, wasFull, answeredSinceFetch]);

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
    setAnsweredSinceFetch(true);
    if (result.merged.length > 0) bumpLibraryRevision();
  };

  const tickedFor = (g: (typeof groups)[number]) =>
    tickEdits.get(g.keep.id) ?? defaultTicked(g.candidates);
  const plannedMerges = groups
    .map((g) => ({
      keep: g.keep,
      ids: g.candidates
        .map((c) => c.merge.id)
        .filter((id) => tickedFor(g).has(id)),
    }))
    .filter((m) => m.ids.length > 0);
  const plannedCount = plannedMerges.reduce((n, m) => n + m.ids.length, 0);

  /** Merges every ticked group in every card; unticked ones stay to be checked. */
  const mergeAllTicked = async () => {
    if (plannedCount === 0) return;
    const shownKeeps = new Set(groups.slice(0, visibleCount).map((g) => g.keep.id));
    const unseen = plannedMerges.filter((m) => !shownKeeps.has(m.keep.id)).length;
    const ok = await confirmAction(
      `Merge ${plural(plannedCount, "group")} into ${plural(plannedMerges.length, "person", "people")}?`,
      "Merge all",
      `Every ticked group joins its person${
        unseen > 0
          ? `, including ${plural(unseen, "card")} further down you haven't scrolled to yet`
          : ""
      }. Unticked groups stay here to check. Nothing is deleted.`,
    );
    if (!ok) return;
    setBulk({ done: 0, total: plannedMerges.length });
    // Who each merged-away person now belongs to, so groups ticked under a person that was
    // itself merged earlier in this run follow it to its new home.
    const joinedInto = new Map<string, string>();
    const home = (id: string): string => {
      let at = id;
      while (joinedInto.has(at)) at = joinedInto.get(at)!;
      return at;
    };
    let faces = 0;
    let failed = 0;
    for (const [i, m] of plannedMerges.entries()) {
      const target = home(m.keep.id);
      const ids = m.ids.filter((id) => !joinedInto.has(id) && id !== target);
      if (ids.length > 0) {
        try {
          const res = await mergePeople({
            source_person_ids: ids,
            target_person_id: target,
            respect_not_same: true,
          });
          faces += res.merged_faces;
          ids.forEach((id) => joinedInto.set(id, target));
        } catch {
          failed += 1;
        }
      }
      setBulk({ done: i + 1, total: plannedMerges.length });
    }
    setItems((prev) =>
      prev.filter(
        (s) => !joinedInto.has(s.keep.id) && !joinedInto.has(s.merge.id),
      ),
    );
    // Cards that stay keep their hand-made ticks (unticked groups stay unticked).
    setTickEdits((prev) => {
      const next = new Map<string, Set<string>>();
      for (const [keepId, ticked] of prev) {
        if (joinedInto.has(keepId)) continue;
        next.set(keepId, new Set([...ticked].filter((id) => !joinedInto.has(id))));
      }
      return next;
    });
    setBulk(null);
    if (joinedInto.size > 0) {
      setAnsweredSinceFetch(true);
      notifySuccess(
        `Merged ${plural(joinedInto.size, "group")} (${plural(faces, "face")})`,
      );
      bumpLibraryRevision();
    }
    if (failed > 0)
      notifyError(
        new Error(`${failed} could not be merged`),
        "Some merges failed",
      );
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
            {plural(groups.length, "person", "people")} may also appear under
            other groups. Likely matches are ticked; unticked groups won&apos;t
            be suggested again. Nothing is deleted.
          </span>
        </div>
        {plannedCount > 0 && (
          <button
            type="button"
            className="button button-primary"
            disabled={bulk !== null}
            onClick={() => void mergeAllTicked()}
          >
            <GitMerge size={13} />
            <span>
              {bulk
                ? `Merging… ${bulk.done}/${bulk.total}`
                : `Merge all ticked (${plannedCount})`}
            </span>
          </button>
        )}
      </div>
      <div className="match-card-list">
        {groups.slice(0, visibleCount).map((g) => (
          <PersonMatchCard
            key={`${g.keep.id}:${g.candidates.map((c) => c.merge.id).join(",")}`}
            keep={g.keep}
            candidates={g.candidates}
            onDone={(result) => handleDone(g.keep.id, result)}
            onLater={() => setHidden((prev) => new Set(prev).add(g.keep.id))}
            ticked={tickedFor(g)}
            onTickedChange={(next) =>
              setTickEdits((prev) => new Map(prev).set(g.keep.id, next))
            }
            disabled={bulk !== null}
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
