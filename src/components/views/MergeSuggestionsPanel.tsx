import { UndoPeople } from '../FaceReview';
import React, { useEffect, useMemo, useState } from 'react';
import { GitMerge, Users } from 'lucide-react';
import {
  ApiClientError,
  getMergeSuggestions,
  mergeReviewedPeople,
  dismissMergeSuggestion,
  faceThumbUrl,
  getSampleFaces,
} from '../../lib/api';
import { confirmAction, notifyError, notifySuccess } from '../../store/feedback';
import { plural } from '../../lib/format';
import { useAppStore } from '../../store/useAppStore';
import type { PersonMergeSuggestion, PersonSummary } from '../../types/api';
import { EmptyState } from '../ui';
import { defaultTicked, type MatchResult, PersonMatchCard } from './PeopleView';

const pairKey = (s: PersonMergeSuggestion) => `${s.keep.id}:${s.merge.id}`;

function ProfileSamples({ person, label }: { person: PersonSummary; label: string }) {
  const [samples, setSamples] = useState<string[]>();
  const [failed, setFailed] = useState(false);
  const [retry, setRetry] = useState(0);
  useEffect(() => {
    const request = new AbortController();
    setFailed(false);
    void getSampleFaces(person.id, request.signal)
      .then((items) => {
        if (!request.signal.aborted) setSamples(items);
      })
      .catch(() => {
        if (!request.signal.aborted) setFailed(true);
      });
    return () => request.abort();
  }, [person.id, retry]);
  const ids = [
    ...new Set([...(person.cover_face_id ? [person.cover_face_id] : []), ...(samples ?? [])]),
  ].slice(0, 6);
  return (
    <article>
      <span className="view-subtitle">{label}</span>
      <h3>
        {person.name || 'Unnamed'} · {plural(person.face_count, 'face')}
      </h3>
      <div>
        {ids.map((id) => (
          <img
            key={id}
            src={faceThumbUrl(id)}
            loading="lazy"
            decoding="async"
            alt={`Sample of ${person.name || 'unnamed person'}`}
          />
        ))}
      </div>
      {failed ? (
        <button type="button" className="button" onClick={() => setRetry((n) => n + 1)}>
          Retry samples
        </button>
      ) : !samples ? (
        <small>Loading samples…</small>
      ) : ids.length === 0 ? (
        <small>No sample photos available</small>
      ) : null}
    </article>
  );
}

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

// A survivor may appear in other cards too. Carry the server's new name,
// cover, count and revision into all subsequent decisions on this page.
function updateProfiles(items: PersonMergeSuggestion[], people: PersonSummary[]) {
  if (people.length === 0) return items;
  const updated = new Map(people.map((p) => [p.id, p]));
  return items.map((pair) => {
    const keep = updated.get(pair.keep.id) ?? pair.keep;
    const merge = updated.get(pair.merge.id) ?? pair.merge;
    return keep === pair.keep && merge === pair.merge ? pair : { ...pair, keep, merge };
  });
}

/** "Same person?": one card per person with every group that may be them. */
export const MergeSuggestionsPanel: React.FC = () => {
  const bumpLibraryRevision = useAppStore((s) => s.bumpLibraryRevision);
  const [items, setItems] = useState<PersonMergeSuggestion[]>([]);
  const [loading, setLoading] = useState(true);
  const [failed, setFailed] = useState(false);
  const [guided, setGuided] = useState(false);
  const [skipped, setSkipped] = useState(new Set<string>());
  const [hidden, setHidden] = useState<Set<string>>(new Set());
  const [visibleCount, setVisibleCount] = useState(PAGE_SIZE);
  const [round, setRound] = useState(0);
  const [stale, setStale] = useState(false);
  const reloadAfterUndo = () => {
    setStale(false);
    setTickEdits(new Map());
    setHidden(new Set());
    setSkipped(new Set());
    setRound((n) => n + 1);
  };
  const [wasFull, setWasFull] = useState(false);
  // Something was merged or answered since the last fetch (only then can a new fetch differ).
  const [answeredSinceFetch, setAnsweredSinceFetch] = useState(false);
  // Ticks changed by hand, per card (cards not in here use the likely matches).
  const [tickEdits, setTickEdits] = useState<Map<string, Set<string>>>(new Map());
  const [bulk, setBulk] = useState(false);

  // Loaded once per visit: answering a card removes it in place instead of reloading, so the
  // rest of the list doesn't jump around while you work through it.
  useEffect(() => {
    const request = new AbortController();
    setFailed(false);
    setLoading(true);
    getMergeSuggestions(false, request.signal)
      .then((res) => {
        if (request.signal.aborted) return;
        const list = Array.isArray(res?.items) ? res.items : [];
        setItems(list);
        setWasFull(list.length >= SERVER_PAGE);
        setAnsweredSinceFetch(false);
      })
      .catch(() => {
        if (!request.signal.aborted) {
          setFailed(true);
          setWasFull(false);
          setItems([]);
        }
      })
      .finally(() => {
        if (!request.signal.aborted) setLoading(false);
      });
    return () => request.abort();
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
    if (result.merged.length || result.dismissed.length) setAnsweredSinceFetch(true);
    const gone = new Set(result.merged);
    const answered = new Set([...result.merged, ...result.dismissed]);
    setItems((prev) =>
      updateProfiles(
        prev.filter(
          (s) =>
            !gone.has(s.keep.id) &&
            !gone.has(s.merge.id) &&
            !(s.keep.id === keepId && answered.has(s.merge.id)) &&
            !(s.merge.id === keepId && answered.has(s.keep.id)),
        ),
        result.person ? [result.person] : [],
      ),
    );
  };

  const tickedFor = (g: (typeof groups)[number]) =>
    tickEdits.get(g.keep.id) ?? defaultTicked(g.candidates);
  const plannedMerges = groups
    .map((g) => {
      const ticked = tickedFor(g);
      const selected = g.candidates.map((c) => c.merge).filter((p) => ticked.has(p.id));
      return { keep: g.keep, ids: selected.map((p) => p.id), selected };
    })
    .filter((m) => m.ids.length > 0);
  const plannedCount = plannedMerges.reduce((n, m) => n + m.ids.length, 0);

  /** Merges every ticked group in every card; unticked ones stay to be checked. */
  const mergeAllTicked = async () => {
    if (plannedCount === 0) return;
    const shownKeeps = new Set(groups.slice(0, visibleCount).map((g) => g.keep.id));
    const unseen = plannedMerges.filter((m) => !shownKeeps.has(m.keep.id)).length;
    const ok = await confirmAction(
      `Merge ${plural(plannedCount, 'selected group')}?`,
      'Merge all',
      `Every ticked group joins its person${
        unseen > 0
          ? `, including ${plural(unseen, 'card')} further down you haven't scrolled to yet`
          : ''
      }. Unticked groups stay for review. Undo restores the whole batch.`,
    );
    if (!ok) return;
    setBulk(true);
    try {
      const { merged, people } = await mergeReviewedPeople(
        plannedMerges.map(({ keep, ids }) => [keep.id, ids]),
        plannedMerges.flatMap(({ keep, selected }) => [keep, ...selected]),
      );
      setAnsweredSinceFetch(merged > 0);
      const gone = new Set(plannedMerges.flatMap((m) => m.ids));
      setItems((prev) =>
        updateProfiles(
          prev.filter((s) => !gone.has(s.keep.id) && !gone.has(s.merge.id)),
          people,
        ),
      );
      // Preserve deliberate unticks on the remaining cards, even when
      // a high-confidence suggestion would otherwise default to selected.
      notifySuccess(`Merged ${plural(merged, 'group')} · Undo is available in People`);
      bumpLibraryRevision();
    } catch (err) {
      if (err instanceof ApiClientError && err.status === 409) setStale(true);
      else notifyError(err, 'Could not save the selected merges');
    } finally {
      setBulk(false);
    }
  };

  if (loading) {
    return (
      <div className="view-loading" role="status">
        Looking for people who appear twice…
      </div>
    );
  }
  if (failed || stale)
    return (
      <div role="alert" className="error-banner">
        {stale
          ? 'A profile changed. Your last selection was not saved.'
          : 'Could not load matching faces.'}{' '}
        <button type="button" className="button" onClick={reloadAfterUndo}>
          {stale ? 'Refresh matches' : 'Retry'}
        </button>
      </div>
    );
  if (guided && groups.length > 0) {
    const pairs = groups.flatMap((g) => g.candidates).filter((pair) => !skipped.has(pairKey(pair)));
    const pair = pairs[0];
    const decide = async (merge: boolean) => {
      setBulk(true);
      try {
        const target = pair.keep.id,
          id = pair.merge.id;
        let person = pair.keep;
        if (merge) {
          const result = await mergeReviewedPeople([[target, [id]]], [pair.keep, pair.merge]);
          person = result.people[0] ?? person;
        } else {
          await dismissMergeSuggestion(target, id, {
            [target]: pair.keep.updated_at_ms,
            [id]: pair.merge.updated_at_ms,
          });
        }
        handleDone(target, {
          merged: merge ? [id] : [],
          dismissed: merge ? [] : [id],
          person,
        });
        bumpLibraryRevision();
        notifySuccess(
          merge ? 'Profiles merged. Undo is available.' : 'These profiles will be kept apart.',
        );
      } catch (err) {
        if (err instanceof ApiClientError && err.status === 409) setStale(true);
        else notifyError(err, 'Could not save your decision');
      } finally {
        setBulk(false);
      }
    };
    return (
      <section className="guided-people" aria-label="Compare people">
        <div className="row">
          <strong>
            {pair
              ? `${plural(pairs.length, 'comparison')} left`
              : 'All remaining pairs were skipped'}
          </strong>
          <button type="button" className="button" disabled={bulk} onClick={() => setGuided(false)}>
            Back to groups
          </button>
          <UndoPeople onUndo={reloadAfterUndo} disabled={bulk} />
        </div>
        {pair ? (
          <div key={pairKey(pair)}>
            <div className="guided-pair">
              <ProfileSamples person={pair.keep} label="Keep this profile" />
              <ProfileSamples person={pair.merge} label="Possible match" />
            </div>
            <p>
              <strong>Face similarity {pair.similarity.toFixed(2)}</strong> ·{' '}
              {pair.confidence
                ? `${Math.round(pair.confidence * 100)}% of sampled faces agree`
                : 'Limited supporting evidence'}
            </p>
            <p className="view-subtitle">
              Agreement measures how often samples in the smaller group match the other profile most
              closely. It is not a probability.
            </p>
            <div className="row">
              <button
                type="button"
                className="button button-primary"
                disabled={bulk}
                onClick={() => void decide(true)}
              >
                Same person · Merge
              </button>
              <button
                type="button"
                className="button"
                disabled={bulk}
                onClick={() => void decide(false)}
              >
                Different people
              </button>
              <button
                type="button"
                className="button"
                disabled={bulk}
                onClick={() => setSkipped((old) => new Set(old).add(pairKey(pair)))}
              >
                Skip for now
              </button>
            </div>
            <small>
              Different people keeps the pair apart in future suggestions and automatic merges. Skip
              leaves it for later.
            </small>
          </div>
        ) : (
          <button type="button" className="button" onClick={() => setSkipped(new Set())}>
            Review skipped pairs
          </button>
        )}
      </section>
    );
  }
  if (groups.length === 0) {
    return (
      <>
        <UndoPeople onUndo={reloadAfterUndo} disabled={bulk} />
        <EmptyState
          icon={<Users size={28} strokeWidth={1.3} />}
          title={hidden.size ? 'All remaining groups were set aside' : 'Nothing to check'}
          actions={
            hidden.size ? (
              <button className="button" type="button" onClick={() => setHidden(new Set())}>
                Show skipped groups
              </button>
            ) : undefined
          }
          description="Possible duplicates will appear here when they are ready for review."
        />
      </>
    );
  }

  return (
    <section className="merge-suggestions" aria-label="Suggested merges">
      <div className="merge-suggestions-head">
        <div>
          <strong>Same person?</strong>
          <span className="merge-suggestions-sub">
            {plural(groups.length, 'person', 'people')} may also appear under other groups. Saving a
            card keeps unticked people apart. Merge all ticked leaves the others for review.
          </span>
        </div>
        <UndoPeople onUndo={reloadAfterUndo} disabled={bulk} />
        <button
          type="button"
          className="button"
          disabled={bulk}
          onClick={() => {
            setSkipped(new Set());
            setGuided(true);
          }}
        >
          Compare one pair at a time
        </button>
        {plannedCount > 0 && (
          <button
            type="button"
            className="button button-primary"
            disabled={bulk}
            onClick={() => void mergeAllTicked()}
          >
            <GitMerge size={13} />
            <span>{bulk ? 'Merging…' : `Merge all ticked (${plannedCount})`}</span>
          </button>
        )}
      </div>
      <div className="match-card-list">
        {groups.slice(0, visibleCount).map((g) => (
          <PersonMatchCard
            key={`${g.keep.id}:${g.candidates.map((c) => c.merge.id).join(',')}`}
            keep={g.keep}
            candidates={g.candidates}
            onDone={(result) => handleDone(g.keep.id, result)}
            onStale={() => setStale(true)}
            onLater={() => setHidden((prev) => new Set(prev).add(g.keep.id))}
            ticked={tickedFor(g)}
            onTickedChange={(next) => setTickEdits((prev) => new Map(prev).set(g.keep.id, next))}
            disabled={bulk}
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
