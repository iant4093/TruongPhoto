import React, { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
  ArrowLeft,
  Check,
  Eye,
  EyeOff,
  GitMerge,
  Pencil,
  Pin,
  Sparkles,
  User,
  Users,
  X,
  MoreHorizontal,
} from 'lucide-react';
import {
  dismissMergeSuggestion,
  faceThumbUrl,
  getMergeSuggestions,
  getPersonLookalikes,
  listPeople,
  listPersonAssets,
  mergePeople,
  triggerFaceClustering,
  updatePerson,
} from '../../lib/api';
import { assetsTrashedRevision, observeAssetsTrashed } from '../../lib/assetPatches';
import { plural } from '../../lib/format';
import { confirmAction, notifyError, notifySuccess } from '../../store/feedback';
import { useCleanupTab } from '../../store/cleanupTab';
import { errorMessage, useAppStore } from '../../store/useAppStore';
import type { AssetSummary, PersonMergeSuggestion, PersonSummary } from '../../types/api';
import { openContextMenu } from '../ContextMenu';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';
import { Dropdown } from '../Dropdown';
import { JustifiedTimeline } from '../JustifiedTimeline';
import { Badge, EmptyState, ViewHeader } from '../ui';

export const PersonAvatar: React.FC<{
  person: PersonSummary;
  size?: number;
}> = ({ person, size = 84 }) => {
  const [failedFaceId, setFailedFaceId] = useState<string | null>(null);
  const faceId = person.cover_face_id;
  const showImage = Boolean(faceId && failedFaceId !== faceId);

  return (
    <div className="person-avatar" style={{ width: size, height: size }}>
      {showImage ? (
        <img
          src={faceThumbUrl(faceId!)}
          alt={person.name || 'Unnamed'}
          loading="lazy"
          decoding="async"
          onError={() => setFailedFaceId(faceId)}
        />
      ) : (
        <User size={Math.round(size * 0.36)} strokeWidth={1.3} aria-hidden="true" />
      )}
    </div>
  );
};

interface PersonDetailProps {
  person: PersonSummary;
  isAdmin: boolean;
  onBack: () => void;
  onPersonUpdated: (updated: PersonSummary) => void;
  /** The person was merged into `target` (renamed to a name someone already had). */
  onMergedInto: (target: PersonSummary) => void;
}

/** Another person already called `name` (ignoring case and spaces), hidden people included. */
async function findSameNamedPerson(name: string, excludeId: string): Promise<PersonSummary | null> {
  const key = name.trim().toLowerCase();
  if (!key) return null;
  try {
    const res = await listPeople({ include_hidden: true });
    return (
      res.items.find((p) => p.id !== excludeId && (p.name ?? '').trim().toLowerCase() === key) ??
      null
    );
  } catch {
    return null;
  }
}

/**
 * Renaming someone to a name another person already has: offer to merge them into that person.
 * Returns the person kept when merged; null when there is no such person or the user declined
 * (the caller then just renames).
 */
async function mergeIfNameTaken(personId: string, name: string): Promise<PersonSummary | null> {
  const existing = await findSameNamedPerson(name, personId);
  if (!existing) return null;
  const existingName = existing.name?.trim() || name.trim();
  const ok = await confirmAction(
    `Merge into existing ${existingName}?`,
    'Merge',
    `Someone is already called ${existingName}. Merge combines them into one person; Cancel just renames.`,
  );
  if (!ok) return null;
  const res = await mergePeople({ source_person_ids: [personId], target_person_id: existing.id });
  notifySuccess(`Merged ${plural(res.merged_faces, 'face')} into ${res.person.name || 'Unnamed'}`);
  // Other views (Same person?, people pages, counts) must drop the merged-away person.
  useAppStore.getState().bumpLibraryRevision();
  return res.person;
}

/** Look-alikes at least this confident (share of their faces closest to the person) start ticked. */
const PRESELECT_CONFIDENCE = 0.5;

/** The look-alikes ticked before anyone changes them. */
export function defaultTicked(candidates: PersonMergeSuggestion[]): Set<string> {
  return new Set(
    candidates.filter((c) => (c.confidence ?? 0) >= PRESELECT_CONFIDENCE).map((c) => c.merge.id),
  );
}

export interface MatchResult {
  merged: string[];
  dismissed: string[];
  person?: PersonSummary;
}

/**
 * "Are these all <person>?": the likely matches start ticked, so one click answers the whole
 * card. Ticked groups are merged in; unticked ones are remembered as different people.
 */
export const PersonMatchCard: React.FC<{
  keep: PersonSummary;
  candidates: PersonMergeSuggestion[];
  onDone: (result: MatchResult) => void;
  onLater?: () => void;
  /** Ticked groups, when the parent keeps them (for "merge all"); otherwise kept here. */
  ticked?: Set<string>;
  onTickedChange?: (next: Set<string>) => void;
  disabled?: boolean;
}> = ({ keep, candidates, onDone, onLater, ticked, onTickedChange, disabled = false }) => {
  const [ownTicked, setOwnTicked] = useState<Set<string>>(() => defaultTicked(candidates));
  const selected = ticked ?? ownTicked;
  const [ownBusy, setBusy] = useState(false);
  const busy = ownBusy || disabled;
  const name = keep.name || 'this person';

  const toggle = (id: string) => {
    const next = new Set(selected);
    if (next.has(id)) next.delete(id);
    else next.add(id);
    if (onTickedChange) onTickedChange(next);
    else setOwnTicked(next);
  };

  const submit = async () => {
    const merged = candidates.map((c) => c.merge.id).filter((id) => selected.has(id));
    const dismissed = candidates.map((c) => c.merge.id).filter((id) => !selected.has(id));
    setBusy(true);
    try {
      let person: PersonSummary | undefined;
      if (merged.length > 0) {
        const res = await mergePeople({ source_person_ids: merged, target_person_id: keep.id });
        person = res.person;
        useAppStore.getState().bumpLibraryRevision();
        notifySuccess(`Added ${plural(res.merged_faces, 'face')} to ${keep.name || 'this person'}`);
      }
      // "Not the same" answers only stop repeat suggestions: a failed one must not keep the
      // card (and its already-merged groups) on screen.
      await Promise.allSettled(dismissed.map((id) => dismissMergeSuggestion(keep.id, id)));
      onDone({ merged, dismissed, person });
    } catch (err) {
      notifyError(err, 'Could not save your answer');
      setBusy(false);
    }
  };

  const count = selected.size;
  return (
    <div className="match-card">
      <div className="match-card-head">
        <PersonAvatar person={keep} size={52} />
        <div className="match-card-title">
          <strong>{keep.name ? `Are these also ${keep.name}?` : 'Same person?'}</strong>
          <span>
            {plural(keep.face_count, 'face')} · tap to {count > 0 ? 'untick' : 'tick'} groups
          </span>
        </div>
      </div>
      <div className="match-candidates">
        {candidates.map((c) => {
          const on = selected.has(c.merge.id);
          return (
            <button
              key={c.merge.id}
              type="button"
              className={`match-candidate${on ? ' is-selected' : ''}`}
              aria-pressed={on}
              aria-label={`${on ? 'Same as' : 'Not'} ${name}: ${plural(c.merge.face_count, 'face')}`}
              disabled={busy}
              onClick={() => toggle(c.merge.id)}
            >
              <PersonAvatar person={c.merge} size={56} />
              <span className="match-candidate-check" aria-hidden="true">
                {on && <Check size={12} strokeWidth={3} />}
              </span>
              <span className="match-candidate-count">{c.merge.face_count}</span>
            </button>
          );
        })}
      </div>
      <div className="match-card-actions">
        <button
          type="button"
          className="button button-primary"
          disabled={busy}
          onClick={() => void submit()}
        >
          <GitMerge size={13} />
          <span>{busy ? 'Saving…' : count > 0 ? `Merge ${count}` : 'None are the same'}</span>
        </button>
        {onLater && (
          <button type="button" className="button" disabled={busy} onClick={onLater}>
            Later
          </button>
        )}
      </div>
    </div>
  );
};

/** "Is this also …?": groups that look like a named person, answered in one go. */
const Lookalikes: React.FC<{
  person: PersonSummary;
  onMerged: (updated: PersonSummary) => void;
}> = ({ person, onMerged }) => {
  const [items, setItems] = useState<PersonMergeSuggestion[] | null>(null);

  useEffect(() => {
    let cancelled = false;
    setItems(null);
    getPersonLookalikes(person.id)
      .then((res) => {
        if (!cancelled) setItems(Array.isArray(res?.items) ? res.items : []);
      })
      .catch(() => {
        if (!cancelled) setItems([]);
      });
    return () => {
      cancelled = true;
    };
  }, [person.id]);

  if (!person.name || !items || items.length === 0) return null;

  return (
    <section className="lookalikes" aria-label={`Is this also ${person.name}?`}>
      <PersonMatchCard
        key={items.map((s) => s.merge.id).join(',')}
        keep={person}
        candidates={items}
        onDone={(result) => {
          if (result.person) onMerged(result.person);
          setItems([]);
        }}
      />
    </section>
  );
};

const PersonDetail: React.FC<PersonDetailProps> = ({
  person,
  isAdmin,
  onBack,
  onPersonUpdated,
  onMergedInto,
}) => {
  const libraryRevision = useAppStore((s) => s.libraryRevision);
  const [assets, setAssets] = useState<AssetSummary[]>([]);
  const [totalCount, setTotalCount] = useState(0);
  const [nextCursor, setNextCursor] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [loadingMore, setLoadingMore] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [loadMoreError, setLoadMoreError] = useState(false);
  const seqRef = useRef(0);
  const loadedPersonIdRef = useRef<string | null>(null);
  // How many photos are on screen, so a refresh reloads all of them (not just the first page).
  const loadedCountRef = useRef(0);
  loadedCountRef.current = assets.length;

  const [nameInput, setNameInput] = useState(person.name ?? '');
  const [savingMeta, setSavingMeta] = useState(false);

  useEffect(() => {
    setNameInput(person.name ?? '');
  }, [person.id, person.name]);

  const loadAssets = useCallback(async () => {
    const seq = ++seqRef.current;
    const samePerson = loadedPersonIdRef.current === person.id;
    if (!samePerson) {
      setLoading(true);
    }
    setLoadingMore(false);
    setError(null);
    setLoadMoreError(false);
    const limit = samePerson ? Math.min(Math.max(120, loadedCountRef.current), 500) : 120;
    try {
      const assetsRes = await listPersonAssets(person.id, { limit });
      if (seq !== seqRef.current) return;
      loadedPersonIdRef.current = person.id;
      setAssets(assetsRes.items);
      setNextCursor(assetsRes.next_cursor);
      setTotalCount(assetsRes.total_count);
    } catch (err) {
      if (seq !== seqRef.current) return;
      setError(errorMessage(err));
    } finally {
      if (seq === seqRef.current) {
        setLoading(false);
      }
    }
  }, [person.id]);

  useEffect(() => {
    void loadAssets();
  }, [loadAssets, libraryRevision]);

  const handleLoadMore = useCallback(async () => {
    if (!nextCursor || loadingMore) return;
    const seq = seqRef.current;
    setLoadingMore(true);
    setLoadMoreError(false);
    try {
      const res = await listPersonAssets(person.id, { cursor: nextCursor, limit: 120 });
      if (seq !== seqRef.current) return;
      setAssets((prev) => {
        const seen = new Set(prev.map((a) => a.id));
        return [...prev, ...res.items.filter((a) => !seen.has(a.id))];
      });
      setNextCursor(res.next_cursor);
      setTotalCount(res.total_count);
    } catch (err) {
      if (seq !== seqRef.current) return;
      setLoadMoreError(true);
      notifyError(err, 'Could not load more photos');
    } finally {
      if (seq === seqRef.current) {
        setLoadingMore(false);
      }
    }
  }, [loadingMore, nextCursor, person.id]);

  // Stable, so the grid doesn't re-subscribe to viewer edits on every render.
  const handleAssetUpdated = useCallback((assetId: string, patch: Partial<AssetSummary>) => {
    setAssets((prev) => prev.map((a) => (a.id === assetId ? { ...a, ...patch } : a)));
  }, []);
  const handleAssetsTrashed = useCallback((trashedIds: string[]) => {
    const removed = new Set(trashedIds);
    setAssets((prev) => prev.filter((a) => !removed.has(a.id)));
    setTotalCount((prev) => Math.max(0, prev - trashedIds.length));
  }, []);

  const handleSaveName = async (event: React.FormEvent) => {
    event.preventDefault();
    if (!isAdmin) return;
    setSavingMeta(true);
    try {
      const merged = await mergeIfNameTaken(person.id, nameInput);
      if (merged) {
        onMergedInto(merged);
        return;
      }
      // An empty name clears it (null would mean "leave unchanged").
      const updated = await updatePerson(person.id, { name: nameInput.trim() });
      onPersonUpdated(updated);
      notifySuccess('Updated person name');
    } catch (err) {
      notifyError(err, 'Could not rename person');
    } finally {
      setSavingMeta(false);
    }
  };

  const handleToggleFlag = async (field: 'is_pinned' | 'is_hidden', nextVal: boolean) => {
    if (!isAdmin) return;
    setSavingMeta(true);
    try {
      const updated = await updatePerson(person.id, { [field]: nextVal });
      onPersonUpdated(updated);
      notifySuccess(
        field === 'is_pinned'
          ? nextVal
            ? 'Pinned person'
            : 'Unpinned person'
          : nextVal
            ? 'Hidden person'
            : 'Unhidden person',
      );
    } catch (err) {
      notifyError(err, 'Could not update person');
    } finally {
      setSavingMeta(false);
    }
  };

  return (
    <div>
      <div style={{ marginBottom: 14 }}>
        <button type="button" className="button button-quiet" onClick={onBack}>
          <ArrowLeft size={14} />
          <span>Back to People</span>
        </button>
      </div>

      <div className="person-detail-header">
        <div className="row" style={{ gap: 14, flexWrap: 'wrap' }}>
          <PersonAvatar person={person} size={64} />
          <div>
            <div className="row" style={{ gap: 8, flexWrap: 'wrap' }}>
              <h2 style={{ margin: 0, fontSize: 19 }}>{person.name || 'Unnamed'}</h2>
              {person.is_pinned && <Badge tone="info">Pinned</Badge>}
              {person.is_hidden && <Badge tone="warn">Hidden</Badge>}
            </div>
            <div className="view-subtitle" style={{ marginTop: 4 }}>
              {plural(person.face_count, 'face')} · {plural(totalCount, 'asset')}
            </div>
          </div>
        </div>

        {isAdmin && (
          <div className="row" style={{ gap: 8, flexWrap: 'wrap' }}>
            <form className="row" style={{ gap: 6 }} onSubmit={(e) => void handleSaveName(e)}>
              <input
                aria-label="Person name"
                className="text-input"
                style={{ width: 170 }}
                type="text"
                placeholder="Enter name…"
                value={nameInput}
                onChange={(e) => setNameInput(e.target.value)}
              />
              <button type="submit" className="button button-primary" disabled={savingMeta}>
                Save
              </button>
            </form>

            <button
              type="button"
              className="button"
              disabled={savingMeta}
              onClick={() => void handleToggleFlag('is_pinned', !person.is_pinned)}
            >
              <Pin size={13} />
              <span>{person.is_pinned ? 'Unpin' : 'Pin'}</span>
            </button>

            <button
              type="button"
              className="button"
              disabled={savingMeta}
              onClick={() => void handleToggleFlag('is_hidden', !person.is_hidden)}
            >
              {person.is_hidden ? <Eye size={13} /> : <EyeOff size={13} />}
              <span>{person.is_hidden ? 'Unhide' : 'Hide'}</span>
            </button>
          </div>
        )}
      </div>

      {isAdmin && (
        <Lookalikes
          person={person}
          onMerged={(updated) => {
            onPersonUpdated(updated);
            void loadAssets();
          }}
        />
      )}

      {error && (
        <div className="error-banner error-banner-dismissible" role="alert">
          <span>{error}</span>
          <button type="button" className="button" onClick={() => void loadAssets()}>
            Retry
          </button>
        </div>
      )}

      {loading ? (
        <div className="view-loading" role="status">
          Loading photos…
        </div>
      ) : assets.length > 0 ? (
        <JustifiedTimeline
          assets={assets}
          hasMore={nextCursor !== null && !loadMoreError}
          loadingMore={loadingMore}
          loadMoreError={loadMoreError}
          onLoadMore={handleLoadMore}
          onAssetUpdated={handleAssetUpdated}
          onAssetsTrashed={handleAssetsTrashed}
        />
      ) : (
        <EmptyState
          icon={<Users size={28} strokeWidth={1.3} />}
          title="No visible assets for this person"
          description="Assets containing this person appear here based on your folder access."
        />
      )}
    </div>
  );
};

/** Unnamed people with fewer faces than this are tucked behind "Show small groups". */
const MIN_PERSON_FACES = 3;
/** People cards drawn at first, and added with each "Show more". */
const PEOPLE_PAGE = 300;

/** The people list as last shown, so coming back to People draws instantly while it refreshes. */
let lastPeople: {
  key: string;
  revision: number;
  trashRevision: number;
  items: PersonSummary[];
} | null = null;

export const PeopleView: React.FC = () => {
  const user = useAppStore((s) => s.user);
  const searchQuery = useAppStore((s) => s.searchQuery);
  const setActiveNav = useAppStore((s) => s.setActiveNav);
  const libraryRevision = useAppStore((s) => s.libraryRevision);
  const isAdmin = user?.role === 'admin';

  // Only reused while nothing in the library changed since (a merge or trash elsewhere would
  // otherwise show stale groups that then reshuffle).
  const [remembered] = useState(() =>
    lastPeople?.key === `${user?.id ?? ''}|false` &&
    lastPeople.revision === useAppStore.getState().libraryRevision &&
    lastPeople.trashRevision === assetsTrashedRevision()
      ? lastPeople
      : null,
  );
  const [items, setItems] = useState<PersonSummary[]>(() => remembered?.items ?? []);
  const [loading, setLoading] = useState(() => !remembered);
  const [error, setError] = useState<string | null>(null);
  const [showHidden, setShowHidden] = useState(false);
  const [showSmallGroups, setShowSmallGroups] = useState(false);

  const [selectedPersonId, setSelectedPersonId] = useState<string | null>(null);
  const [selectedPersonSnapshot, setSelectedPersonSnapshot] = useState<PersonSummary | null>(null);

  // Admin inline card rename state
  const [renamingId, setRenamingId] = useState<string | null>(null);
  const [renameText, setRenameText] = useState('');
  const [savingRename, setSavingRename] = useState(false);

  // Admin merge mode state
  const [mergeMode, setMergeMode] = useState(false);
  const [mergeSelectedIds, setMergeSelectedIds] = useState<string[]>([]);
  const mergeSelectedSet = useMemo(() => new Set(mergeSelectedIds), [mergeSelectedIds]);
  // Cards drawn at once (a big library has thousands of people); more with "Show more".
  const [shownCards, setShownCards] = useState(PEOPLE_PAGE);
  // Where the People grid was scrolled to when a person was opened.
  const gridScrollRef = useRef(0);
  const [mergeTargetId, setMergeTargetId] = useState<string>('');
  const [merging, setMerging] = useState(false);

  // Admin clustering state
  const [clustering, setClustering] = useState(false);
  const listSeqRef = useRef(0);
  const hasLoadedOnceRef = useRef(Boolean(remembered));

  const load = useCallback(
    async (includeHidden = showHidden) => {
      const seq = ++listSeqRef.current;
      if (!hasLoadedOnceRef.current) {
        setLoading(true);
      }
      setError(null);
      try {
        const res = await listPeople(isAdmin && includeHidden ? { include_hidden: true } : undefined);
        if (seq !== listSeqRef.current) return;
        hasLoadedOnceRef.current = true;
        setItems(res.items);
        lastPeople = {
          key: `${user?.id ?? ''}|${String(isAdmin && includeHidden)}`,
          revision: useAppStore.getState().libraryRevision,
          trashRevision: assetsTrashedRevision(),
          items: res.items,
        };
      } catch (err) {
        if (seq !== listSeqRef.current) return;
        setError(errorMessage(err));
      } finally {
        if (seq === listSeqRef.current) {
          setLoading(false);
        }
      }
    },
    [isAdmin, showHidden, user?.id],
  );

  useEffect(() => {
    void load(showHidden);
  }, [load, showHidden, libraryRevision]);
  // Photos trashed in place (a person's grid, the viewer) change counts and covers.
  useEffect(() => observeAssetsTrashed(() => void load(showHidden)), [load, showHidden]);

  // "These look like the same person" suggestions (admins only, since merging is admin-only).
  const [suggestions, setSuggestions] = useState<PersonMergeSuggestion[]>([]);
  const [menuOpen, setMenuOpen] = useState(false);
  const menuRef = useRef<HTMLDivElement | null>(null);
  useEffect(() => {
    if (!menuOpen) return;
    const onDown = (e: Event) => {
      if (e.target instanceof Node && !menuRef.current?.contains(e.target)) setMenuOpen(false);
    };
    // Escape layers: with the menu open over merge mode, Escape closes only the menu.
    const layer = pushEscapeLayer();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && isTopEscapeLayer(layer)) {
        e.preventDefault();
        setMenuOpen(false);
      }
    };
    document.addEventListener('pointerdown', onDown);
    document.addEventListener('keydown', onKey);
    return () => {
      document.removeEventListener('pointerdown', onDown);
      document.removeEventListener('keydown', onKey);
      popEscapeLayer(layer);
    };
  }, [menuOpen]);
  const loadSuggestions = useCallback(async () => {
    if (!isAdmin) return;
    try {
      const res = await getMergeSuggestions();
      const items = Array.isArray(res?.items) ? res.items : [];
      setSuggestions(items.filter((s) => s?.keep?.id && s?.merge?.id));
    } catch {
      setSuggestions([]);
    }
  }, [isAdmin]);
  useEffect(() => {
    void loadSuggestions();
  }, [loadSuggestions, libraryRevision]);

  // A person's page opens at the top; "Back to People" returns to where the grid was.
  useLayoutEffect(() => {
    const viewport = document.querySelector('.content-viewport');
    if (viewport) viewport.scrollTop = selectedPersonId ? 0 : gridScrollRef.current;
  }, [selectedPersonId]);
  const openPerson = (personId: string) => {
    gridScrollRef.current = document.querySelector('.content-viewport')?.scrollTop ?? 0;
    setSelectedPersonId(personId);
  };

  useEffect(() => {
    if (!mergeMode) return;
    const layer = pushEscapeLayer();
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape' && isTopEscapeLayer(layer)) {
        event.preventDefault();
        event.stopPropagation();
        setMergeMode(false);
        setMergeSelectedIds([]);
        setMergeTargetId('');
      }
    };
    document.addEventListener('keydown', onKeyDown);
    return () => {
      document.removeEventListener('keydown', onKeyDown);
      popEscapeLayer(layer);
    };
  }, [mergeMode]);

  const selectedPersonFromList = selectedPersonId
    ? items.find((p) => p.id === selectedPersonId) ?? null
    : null;
  const selectedPerson =
    selectedPersonFromList ??
    (selectedPersonId && selectedPersonSnapshot?.id === selectedPersonId
      ? selectedPersonSnapshot
      : null);

  useEffect(() => {
    if (selectedPersonFromList) {
      setSelectedPersonSnapshot(selectedPersonFromList);
    }
  }, [selectedPersonFromList]);

  const handlePersonUpdated = useCallback(
    (updated: PersonSummary) => {
      // Hidden people leave the grid unless hidden people are shown (also when hidden from
      // their own page).
      setItems((prev) => {
        if (updated.is_hidden && !showHidden) return prev.filter((p) => p.id !== updated.id);
        // Unhidden again from their own page: back in the grid.
        if (!prev.some((p) => p.id === updated.id)) return [...prev, updated];
        return prev.map((p) => (p.id === updated.id ? updated : p));
      });
      setSelectedPersonSnapshot((prev) => (prev?.id === updated.id ? updated : prev));
    },
    [showHidden],
  );

  if (selectedPerson) {
    return (
      <PersonDetail
        person={selectedPerson}
        isAdmin={isAdmin}
        onBack={() => {
          setSelectedPersonId(null);
          setSelectedPersonSnapshot(null);
        }}
        onPersonUpdated={handlePersonUpdated}
        onMergedInto={(target) => {
          setItems((prev) =>
            prev
              .filter((p) => p.id !== selectedPerson.id)
              .map((p) => (p.id === target.id ? target : p)),
          );
          setSelectedPersonSnapshot(target);
          setSelectedPersonId(target.id);
        }}
      />
    );
  }

  const handleToggleMergeMode = () => {
    if (!isAdmin) return;
    setMergeMode((prev) => !prev);
    setMergeSelectedIds([]);
    setMergeTargetId('');
  };

  const toggleMergeSelect = (personId: string) => {
    const next = mergeSelectedSet.has(personId)
      ? mergeSelectedIds.filter((id) => id !== personId)
      : [...mergeSelectedIds, personId];
    setMergeSelectedIds(next);
    if (next.length > 0 && !next.includes(mergeTargetId)) {
      setMergeTargetId(next[0]);
    } else if (next.length === 0) {
      setMergeTargetId('');
    }
  };

  const handleMergeSubmit = async () => {
    if (!isAdmin || mergeSelectedIds.length < 2) return;
    const targetId = mergeTargetId && mergeSelectedIds.includes(mergeTargetId)
      ? mergeTargetId
      : mergeSelectedIds[0];
    const sourceIds = mergeSelectedIds.filter((id) => id !== targetId);
    if (sourceIds.length === 0) return;

    setMerging(true);
    try {
      const res = await mergePeople({
        source_person_ids: sourceIds,
        target_person_id: targetId,
      });
      notifySuccess(`Merged ${plural(res.merged_faces, 'face')} into ${res.person.name || 'Unnamed'}`);
      // Other views (Same person?, people pages, counts) must drop the merged-away groups.
      useAppStore.getState().bumpLibraryRevision();
      setMergeMode(false);
      setMergeSelectedIds([]);
      setMergeTargetId('');
      await load(showHidden);
    } catch (err) {
      notifyError(err, 'Could not merge people');
    } finally {
      setMerging(false);
    }
  };

  const handleRunClustering = async () => {
    if (!isAdmin) return;
    setClustering(true);
    try {
      const res = await triggerFaceClustering();
      const merged = res.people_merged ?? 0;
      notifySuccess(
        `Clustering complete: ${plural(res.clusters_created, 'cluster')}, ${plural(res.faces_assigned, 'face')} assigned${merged > 0 ? `, ${plural(merged, 'duplicate person', 'duplicate people')} merged` : ''}`,
      );
      void loadSuggestions();
      await load(showHidden);
    } catch (err) {
      notifyError(err, 'Face clustering failed');
    } finally {
      setClustering(false);
    }
  };

  const handleInlineRenameSubmit = async (event: React.FormEvent, personId: string) => {
    event.preventDefault();
    event.stopPropagation();
    if (!isAdmin) return;
    setSavingRename(true);
    try {
      const merged = await mergeIfNameTaken(personId, renameText);
      if (merged) {
        setItems((prev) =>
          prev.filter((p) => p.id !== personId).map((p) => (p.id === merged.id ? merged : p)),
        );
        setRenamingId(null);
        return;
      }
      const updated = await updatePerson(personId, { name: renameText.trim() });
      handlePersonUpdated(updated);
      setRenamingId(null);
      notifySuccess('Renamed person');
    } catch (err) {
      notifyError(err, 'Could not rename person');
    } finally {
      setSavingRename(false);
    }
  };

  const handleCardToggleFlag = async (
    event: React.MouseEvent,
    person: PersonSummary,
    field: 'is_pinned' | 'is_hidden',
  ) => {
    event.stopPropagation();
    if (!isAdmin) return;
    try {
      const updated = await updatePerson(person.id, { [field]: !person[field] });
      handlePersonUpdated(updated);
    } catch (err) {
      notifyError(err, 'Could not update person');
    }
  };

  const query = searchQuery.trim().toLowerCase();
  // Unnamed groups with only a couple of faces are mostly the same people seen from another
  // angle or in poor light; keep them out of the way unless asked for (or searched by name).
  const isSmallGroup = (p: (typeof items)[number]) => !p.name && p.face_count < MIN_PERSON_FACES;
  const smallGroupCount = items.filter(isSmallGroup).length;
  const visible = query
    ? items.filter((p) => (p.name ?? 'Unnamed').toLowerCase().includes(query))
    : showSmallGroups || mergeMode
      ? items
      : items.filter((p) => !isSmallGroup(p));

  return (
    <div>
      <ViewHeader
        title="People"
        subtitle={
          loading && items.length === 0
            ? '\u00A0'
            : `${plural(items.length - (query || showSmallGroups || mergeMode ? 0 : smallGroupCount), 'person', 'people')} visible in your allowed folders`
        }
        actions={
          isAdmin ? (
            <>
              {/* In the header (not above the grid) so it can appear after the people load
                  without pushing the grid down. */}
              {!mergeMode && !query && suggestions.length > 0 && (
                <button
                  type="button"
                  className="button"
                  title="Some people may also appear under another group"
                  onClick={() => {
                    useCleanupTab.getState().setTab('people');
                    setActiveNav('duplicates');
                  }}
                >
                  <Users size={14} />
                  <span>
                    {plural(new Set(suggestions.map((s) => s.keep.id)).size, 'match', 'matches')} to
                    check
                  </span>
                </button>
              )}
              <div className="people-menu-wrap" ref={menuRef}>
                <button
                  type="button"
                  className="button"
                  aria-label="More people options"
                  aria-haspopup="menu"
                  aria-expanded={menuOpen}
                  onClick={() => setMenuOpen((v) => !v)}
                >
                  <MoreHorizontal size={15} />
                </button>
                {menuOpen && (
                  <div className="people-menu" role="menu" aria-label="People options">
                    <button
                      type="button"
                      role="menuitem"
                      onClick={() => {
                        setMenuOpen(false);
                        handleToggleMergeMode();
                      }}
                    >
                      <GitMerge size={14} />
                      <span>{mergeMode ? 'Exit merge' : 'Merge people'}</span>
                    </button>
                    <button
                      type="button"
                      role="menuitem"
                      disabled={clustering}
                      onClick={() => {
                        setMenuOpen(false);
                        void handleRunClustering();
                      }}
                    >
                      <Sparkles size={14} />
                      <span>{clustering ? 'Clustering…' : 'Run face clustering'}</span>
                    </button>
                    <div className="people-menu-sep" role="separator" />
                    <button
                      type="button"
                      role="menuitemcheckbox"
                      aria-checked={showHidden}
                      onClick={() => {
                        setMenuOpen(false);
                        setShowHidden((v) => !v);
                      }}
                    >
                      {showHidden ? <Check size={14} /> : <span className="people-menu-check" />}
                      <span>Show hidden people</span>
                    </button>
                    {smallGroupCount > 0 && (
                      <button
                        type="button"
                        role="menuitemcheckbox"
                        aria-checked={showSmallGroups}
                        title="Unnamed groups with fewer than 3 faces, often the same person from another angle"
                        onClick={() => {
                          setMenuOpen(false);
                          setShowSmallGroups((v) => !v);
                        }}
                      >
                        {showSmallGroups ? (
                          <Check size={14} />
                        ) : (
                          <span className="people-menu-check" />
                        )}
                        <span>Show {smallGroupCount.toLocaleString()} small groups</span>
                      </button>
                    )}
                  </div>
                )}
              </div>
            </>
          ) : undefined
        }
      />

      {isAdmin && mergeMode && (
        <div className="person-merge-bar" role="region" aria-label="Merge people">
          <div className="row" style={{ flexWrap: 'wrap', gap: 10 }}>
            <span style={{ fontSize: 12, fontWeight: 500 }}>
              {mergeSelectedIds.length < 2
                ? `Select at least 2 people to merge (${mergeSelectedIds.length} selected)`
                : `${mergeSelectedIds.length} selected`}
            </span>

            {mergeSelectedIds.length >= 2 && (
              <div className="row" style={{ gap: 6, fontSize: 12, flexWrap: 'wrap', maxWidth: '100%' }}>
                <span className="workspace-label">Merge into:</span>
                <Dropdown
                  label="Target person"
                  value={mergeTargetId}
                  options={mergeSelectedIds.map((id) => {
                    const p = items.find((item) => item.id === id);
                    return [
                      id,
                      `${p?.name || 'Unnamed'} (${plural(p?.face_count ?? 0, 'face')})`,
                    ] as const;
                  })}
                  onChange={(val) => setMergeTargetId(val)}
                />
              </div>
            )}
          </div>

          <div className="row" style={{ gap: 8 }}>
            <button
              type="button"
              className="button button-primary"
              disabled={mergeSelectedIds.length < 2 || merging}
              onClick={() => void handleMergeSubmit()}
            >
              {merging ? 'Merging…' : 'Merge Selected'}
            </button>
            <button type="button" className="button" onClick={handleToggleMergeMode}>
              Cancel
            </button>
          </div>
        </div>
      )}

      {error && (
        <div className="error-banner error-banner-dismissible" role="alert">
          <span>{error}</span>
          <button type="button" className="button" onClick={() => void load(showHidden)}>
            Retry
          </button>
        </div>
      )}


      {loading ? (
        <div className="view-loading" role="status">
          Loading people…
        </div>
      ) : visible.length > 0 ? (
        <>
        <div className="people-grid">
          {visible.slice(0, shownCards).map((person) => {
            const isMergeSelected = mergeMode && mergeSelectedSet.has(person.id);
            const isRenaming = isAdmin && renamingId === person.id;

            return (
              <div
                key={person.id}
                role="button"
                tabIndex={0}
                className={`person-card${isMergeSelected ? ' is-selected' : ''}`}
                aria-label={person.name || 'Unnamed'}
                aria-pressed={mergeMode ? isMergeSelected : undefined}
                onClick={() => {
                  if (mergeMode) {
                    toggleMergeSelect(person.id);
                  } else if (!isRenaming) {
                    openPerson(person.id);
                  }
                }}
                onContextMenu={(e) =>
                  openContextMenu(e, [
                    {
                      id: 'person-open',
                      label: 'View Photos',
                      icon: <Eye size={14} />,
                      onSelect: () => openPerson(person.id),
                    },
                    ...(isAdmin
                      ? [
                          {
                            id: 'person-rename',
                            label: 'Rename Person',
                            icon: <Pencil size={14} />,
                            onSelect: () => {
                              setRenamingId(person.id);
                              setRenameText(person.name || '');
                            },
                          },
                          {
                            id: 'person-pin',
                            label: person.is_pinned ? 'Unpin Person' : 'Pin to Top',
                            icon: <Pin size={14} />,
                            onSelect: async () => {
                              try {
                                const updated = await updatePerson(person.id, {
                                  is_pinned: !person.is_pinned,
                                });
                                handlePersonUpdated(updated);
                              } catch (err) {
                                notifyError(err, 'Could not update person');
                              }
                            },
                          },
                          {
                            id: 'person-hide',
                            label: person.is_hidden ? 'Unhide Person' : 'Hide Person',
                            icon: person.is_hidden ? <Eye size={14} /> : <EyeOff size={14} />,
                            onSelect: async () => {
                              try {
                                const updated = await updatePerson(person.id, {
                                  is_hidden: !person.is_hidden,
                                });
                                handlePersonUpdated(updated);
                              } catch (err) {
                                notifyError(err, 'Could not update person');
                              }
                            },
                          },
                        ]
                      : []),
                  ])
                }
                onKeyDown={(e) => {
                  if (e.target !== e.currentTarget) return;
                  if (e.key === 'Enter' || e.key === ' ') {
                    e.preventDefault();
                    if (mergeMode) toggleMergeSelect(person.id);
                    else if (!isRenaming) openPerson(person.id);
                  }
                }}
              >
                <PersonAvatar person={person} />

                {isRenaming ? (
                  <form
                    className="stack"
                    style={{ width: '100%' }}
                    onClick={(e) => e.stopPropagation()}
                    onSubmit={(e) => void handleInlineRenameSubmit(e, person.id)}
                  >
                    <input
                      aria-label={`Rename ${person.name || 'Unnamed'}`}
                      className="text-input"
                      type="text"
                      value={renameText}
                      autoFocus
                      onChange={(e) => setRenameText(e.target.value)}
                      onKeyDown={(e) => {
                        if (e.key === 'Escape') {
                          e.preventDefault();
                          e.stopPropagation();
                          setRenamingId(null);
                        }
                      }}
                    />
                    <div className="row" style={{ justifyContent: 'center', gap: 6 }}>
                      <button
                        type="submit"
                        className="button button-primary"
                        disabled={savingRename}
                        aria-label="Save name"
                      >
                        <Check size={12} />
                        <span>Save</span>
                      </button>
                      <button
                        type="button"
                        className="button"
                        aria-label="Cancel rename"
                        onClick={(e) => {
                          e.stopPropagation();
                          setRenamingId(null);
                        }}
                      >
                        <X size={12} />
                      </button>
                    </div>
                  </form>
                ) : (
                  <strong style={{ fontSize: 13 }}>{person.name || 'Unnamed'}</strong>
                )}

                <div className="view-subtitle" style={{ marginTop: 0 }}>
                  {plural(person.face_count, 'face')}
                </div>

                <div className="row" style={{ gap: 4, flexWrap: 'wrap', justifyContent: 'center' }}>
                  {person.is_pinned && <Badge tone="info">Pinned</Badge>}
                  {person.is_hidden && <Badge tone="warn">Hidden</Badge>}
                </div>

                {isAdmin && !mergeMode && !isRenaming && (
                  <div
                    className="row"
                    style={{ gap: 4, marginTop: 2, flexWrap: 'wrap', justifyContent: 'center' }}
                  >
                    <button
                      type="button"
                      className="button button-quiet"
                      style={{ minHeight: 26, padding: '2px 7px', fontSize: 11 }}
                      onClick={(e) => {
                        e.stopPropagation();
                        setRenamingId(person.id);
                        setRenameText(person.name ?? '');
                      }}
                    >
                      <Pencil size={11} />
                      <span>Rename</span>
                    </button>
                    <button
                      type="button"
                      className="button button-quiet"
                      style={{ minHeight: 26, padding: '2px 7px', fontSize: 11 }}
                      aria-label={person.is_pinned ? `Unpin ${person.name || 'Unnamed'}` : `Pin ${person.name || 'Unnamed'}`}
                      onClick={(e) => void handleCardToggleFlag(e, person, 'is_pinned')}
                    >
                      <Pin size={11} />
                    </button>
                    <button
                      type="button"
                      className="button button-quiet"
                      style={{ minHeight: 26, padding: '2px 7px', fontSize: 11 }}
                      aria-label={person.is_hidden ? `Unhide ${person.name || 'Unnamed'}` : `Hide ${person.name || 'Unnamed'}`}
                      onClick={(e) => void handleCardToggleFlag(e, person, 'is_hidden')}
                    >
                      {person.is_hidden ? <Eye size={11} /> : <EyeOff size={11} />}
                    </button>
                  </div>
                )}
              </div>
            );
          })}
        </div>
        {visible.length > shownCards && (
          <button
            type="button"
            className="button"
            style={{ marginTop: 12 }}
            onClick={() => setShownCards((n) => n + PEOPLE_PAGE)}
          >
            Show more ({(visible.length - shownCards).toLocaleString()} more)
          </button>
        )}
        </>
      ) : items.length > 0 && searchQuery.trim() ? (
        <EmptyState
          icon={<Users size={28} strokeWidth={1.3} />}
          title={`No people match "${searchQuery.trim()}"`}
          description="Try a different name or clear the search box to see everyone."
        />
      ) : (
        <EmptyState
          icon={<Users size={28} strokeWidth={1.3} />}
          title="No people clustered yet"
          description="Faces detected in your allowed folders are grouped into people automatically."
          actions={
            isAdmin ? (
              <button
                type="button"
                className="button button-primary"
                disabled={clustering}
                onClick={() => void handleRunClustering()}
              >
                <Sparkles size={14} />
                <span>{clustering ? 'Clustering…' : 'Run Face Clustering'}</span>
              </button>
            ) : undefined
          }
        />
      )}
    </div>
  );
};
