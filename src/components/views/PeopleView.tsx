import { personLookupKey } from '../../lib/personNames';
import { onProfileReset } from '../../lib/profileCache';
import { FaceSamples, RebuildPeople, UndoPeople, RepeatedAssignments } from '../FaceReview';
import React, { useCallback, useLayoutEffect, useMemo, useEffect, useRef, useState } from 'react';
import {
  ArrowLeft,
  Check,
  Eye,
  EyeOff,
  GitMerge,
  Pencil,
  Pin,
  Sparkles,
  Users,
  X,
  MoreHorizontal,
} from 'lucide-react';
import { useVirtualizer } from '@tanstack/react-virtual';
import {
  ApiClientError,
  getCachedMatchCount,
  getPersonLookalikes,
  getTimelineLayout,
  getTimelinePlaceholders,
  listPeople,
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
import { openContextMenu } from '../PhotoMenu';
import { useActionMenu } from '../useActionMenu';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';
import {
  needsTimelinePreviews,
  patchTimeline,
  refreshTimeline,
  withTimelinePreviews,
  type TimelineIndex,
} from '../../lib/timelineIndex';
import { JustifiedTimeline } from '../JustifiedTimeline';
import { Badge, EmptyState, ViewHeader } from '../ui';

import { useNameReview } from './NameConflictReview';
import { PersonAvatar } from '../PersonAvatar';

export { PersonAvatar } from '../PersonAvatar';

interface PersonDetailProps {
  person: PersonSummary;
  isAdmin: boolean;
  onBack: () => void;
  onPersonUpdated: (updated: PersonSummary) => void;
  /** The person was merged into `target` (renamed to a name someone already had). */
  onMergedInto: (target: PersonSummary) => void;
}

/** Only unnamed, unpinned look-alikes can start ticked. */
const PRESELECT_CONFIDENCE = 0.85;

/** The look-alikes ticked before anyone changes them. */
export function defaultTicked(candidates: PersonMergeSuggestion[]): Set<string> {
  return new Set(
    candidates
      .filter(
        (c) =>
          !c.merge.is_pinned &&
          !c.merge.name?.trim() &&
          (c.confidence ?? 0) >= PRESELECT_CONFIDENCE &&
          c.similarity >= 0.7,
      )
      .map((c) => c.merge.id),
  );
}

export interface MatchResult {
  merged: string[];
  dismissed: string[];
  person?: PersonSummary;
}

/**
 * A partial selection merges only those matches. Recording a negative
 * answer for the remaining faces is a separate, explicit choice.
 */
export const PersonMatchCard: React.FC<{
  keep: PersonSummary;
  candidates: PersonMergeSuggestion[];
  onDone: (result: MatchResult) => void;
  onLater?: () => void;
  onStale?: () => void;
  onSavingChange?: (busy: boolean) => void;
  /** Ticked groups, when the parent keeps them (for "merge all"); otherwise kept here. */
  ticked?: Set<string>;
  onTickedChange?: (next: Set<string>) => void;
  disabled?: boolean;
}> = ({
  keep,
  candidates,
  onDone,
  onLater,
  onStale,
  onSavingChange,
  ticked,
  onTickedChange,
  disabled = false,
}) => {
  const [ownTicked, setOwnTicked] = useState<Set<string>>(() => defaultTicked(candidates));
  const selected = ticked ?? ownTicked;
  const [rejectOthers, setRejectOthers] = useState(false);
  const [ownBusy, setBusy] = useState(false);
  const [comparing, setComparing] = useState(false);
  const busy = ownBusy || disabled;
  const name = keep.name || 'this person';

  const toggle = (id: string) => {
    setRejectOthers(false);
    const next = new Set(selected);
    if (next.has(id)) next.delete(id);
    else next.add(id);
    if (onTickedChange) onTickedChange(next);
    else setOwnTicked(next);
  };

  const submit = async () => {
    if (busy) return;
    let merged = candidates.map((c) => c.merge.id).filter((id) => selected.has(id));
    const dismissed =
      !merged.length || rejectOthers
        ? candidates.map((c) => c.merge.id).filter((id) => !selected.has(id))
        : [];
    setBusy(true);
    onSavingChange?.(true);
    try {
      const res = await mergePeople({
        source_person_ids: merged,
        target_person_id: keep.id,
        respect_not_same: true,
        expected_versions: Object.fromEntries(
          [
            keep,
            ...candidates
              .map((candidate) => candidate.merge)
              .filter((p) => selected.has(p.id) || dismissed.includes(p.id)),
          ].map((p) => [p.id, p.updated_at_ms]),
        ),
        dismiss_ids: dismissed,
      });
      if (res.merged_ids && res.merged_ids.length !== merged.length) {
        notifyError(
          new Error('Some groups conflict with earlier answers or appear together.'),
          'Partial merge',
        );
        merged = res.merged_ids;
      }
      if (merged.length || dismissed.length) useAppStore.getState().bumpLibraryRevision();
      if (merged.length)
        notifySuccess(`Added ${plural(res.merged_faces, 'face')} to ${keep.name || 'this person'}`);
      onDone({ merged, dismissed, person: res.person });
    } catch (err) {
      if (onStale && err instanceof ApiClientError && err.status === 409) onStale();
      else notifyError(err, 'Could not save your answer');
    } finally {
      setBusy(false);
      onSavingChange?.(false);
    }
  };

  const count = candidates.filter((c) => selected.has(c.merge.id)).length;
  return (
    <div className="match-card">
      <div className="match-card-head">
        <PersonAvatar person={keep} size={52} />
        <div className="match-card-title">
          <strong>{keep.name ? `Are these also ${keep.name}?` : 'Same person?'}</strong>
          <span>
            {plural(keep.face_count, 'face')} · {count} of {candidates.length} selected
          </span>
        </div>
      </div>
      <div className="match-candidates">
        {candidates.map((c, index) => {
          const on = selected.has(c.merge.id);
          return (
            <button
              key={c.merge.id}
              type="button"
              className={`match-candidate${on ? ' is-selected' : ''}`}
              aria-pressed={on}
              aria-label={`Group ${index + 1}, ${plural(c.merge.face_count, 'face')}, possible match for ${name}`}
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
      {count > 0 && count < candidates.length ? (
        <label className="match-remaining">
          <input
            type="checkbox"
            checked={rejectOthers}
            disabled={busy}
            onChange={(e) => setRejectOthers(e.target.checked)}
          />
          Also mark the {plural(candidates.length - count, 'unticked group')} as different
        </label>
      ) : count === 0 ? (
        <small>“None are the same” keeps every group on this card separate from {name}.</small>
      ) : null}
      <details className="face-samples" onToggle={(e) => setComparing(e.currentTarget.open)}>
        <summary>Compare more photos</summary>
        {comparing && (
          <>
            <FaceSamples person={keep} matchLabel="Keep" />
            {candidates.map(({ merge }, i) => (
              <FaceSamples
                key={merge.id}
                person={merge}
                matchLabel={`Group ${i + 1}${selected.has(merge.id) ? ' · Selected' : ''}`}
              />
            ))}
          </>
        )}
      </details>
      <div className="match-card-actions">
        <button
          type="button"
          className="button button-primary"
          disabled={busy}
          onClick={() => void submit()}
        >
          <GitMerge size={13} />
          <span>{ownBusy ? 'Saving…' : count > 0 ? `Merge ${count}` : 'None are the same'}</span>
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
    const request = new AbortController();
    setItems(null);
    getPersonLookalikes(person.id, request.signal)
      .then((res) => {
        if (!request.signal.aborted) setItems(Array.isArray(res?.items) ? res.items : []);
      })
      .catch(() => {
        if (!request.signal.aborted) setItems([]);
      });
    return () => request.abort();
  }, [person.id]);

  if (!person.name || !items?.length || items[0].keep.updated_at_ms !== person.updated_at_ms)
    return null;

  return (
    <section className="lookalikes" aria-label={`Is this also ${person.name}?`}>
      <PersonMatchCard
        key={items.map((s) => s.merge.id).join(',')}
        keep={person}
        candidates={items}
        onDone={(result) => {
          if (result.person) onMerged(result.person);
          const done = new Set([...result.merged, ...result.dismissed]);
          setItems(
            items
              .filter((s) => !done.has(s.merge.id))
              .map((s) => (result.person ? { ...s, keep: result.person } : s)),
          );
        }}
      />
    </section>
  );
};

/**
 * The person page's name box. Keeps its own text so typing doesn't redraw the page (and its
 * photo grid, which can hold thousands of photos).
 */
const PersonNameForm: React.FC<{
  person: PersonSummary;
  saving: boolean;
  onSave: (name: string) => void;
}> = ({ person, saving, onSave }) => {
  const [nameInput, setNameInput] = useState(person.name ?? '');
  useEffect(() => {
    setNameInput(person.name ?? '');
  }, [person.id, person.name]);
  return (
    <form
      className="row"
      style={{ gap: 6 }}
      onSubmit={(e) => {
        e.preventDefault();
        onSave(nameInput);
      }}
    >
      <input
        aria-label="Person name"
        className="text-input"
        style={{ width: 170 }}
        type="text"
        placeholder="Enter name…"
        value={nameInput}
        onChange={(e) => setNameInput(e.target.value)}
      />
      <button type="submit" className="button button-primary" disabled={saving}>
        Save
      </button>
    </form>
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
  const [assets, setAssets] = useState<TimelineIndex | null>(null);
  const totalCount = assets?.ids.length ?? 0;
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [showVersions, setShowVersions] = useState(false);
  const [reload, setReload] = useState(0);
  const loadedMode = useRef<boolean | null>(null);
  const assetsRef = useRef(assets);
  assetsRef.current = assets;

  const [savingMeta, setSavingMeta] = useState(false);

  // The whole list's layout comes at once, like the main timeline, so the scroll bar has its
  // final size from the start and can be dragged anywhere; thumbnails still load on screen.
  useEffect(() => {
    const request = new AbortController();
    const { signal } = request;
    const loadAssets = async () => {
      if (loadedMode.current !== showVersions) setLoading(true);
      setError(null);
      const params = { person_id: person.id, collapse_stacks: !showVersions };
      try {
        const layout = await getTimelineLayout(params, signal);
        if (signal.aborted) return;
        loadedMode.current = showVersions;
        const next = refreshTimeline(assetsRef.current, layout);
        setAssets(next);
        if (!needsTimelinePreviews(next.layout)) return;
        void getTimelinePlaceholders(params, signal)
          .then((ph) => {
            if (!signal.aborted)
              setAssets((current) => current && withTimelinePreviews(current, ph));
          })
          .catch(() => {});
      } catch (err) {
        if (!signal.aborted) setError(errorMessage(err));
      } finally {
        if (!signal.aborted) setLoading(false);
      }
    };
    void loadAssets();
    return () => request.abort();
  }, [person.id, showVersions, reload, libraryRevision]);

  const hasVersions = useMemo(
    () =>
      assets?.ids.some((_, i) => assets.layout.stack_counts[assets.positions?.[i] ?? i] > 1) ??
      false,
    [assets],
  );

  const applyChanges = useCallback((ids: string[], patch: Partial<AssetSummary> | 'trash') => {
    setAssets((current) => {
      if (!current) return current;
      const next = patchTimeline(current, ids, patch);
      return next === 'reload' ? current : next;
    });
  }, []);
  const handleAssetUpdated = useCallback(
    (id: string, patch: Partial<AssetSummary>) => {
      applyChanges([id], patch);
    },
    [applyChanges],
  );
  const handleAssetsTrashed = useCallback(
    (ids: string[]) => applyChanges(ids, 'trash'),
    [applyChanges],
  );

  const { reviewName, nameDialog } = useNameReview(person.id);
  const handleSaveName = async (nameInput: string) => {
    if (!isAdmin || savingMeta) return;
    setSavingMeta(true);
    try {
      const merged = await reviewName(person, nameInput);
      if (merged === 'cancel') return;
      if (merged !== 'separate') {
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
      {nameDialog}
      <div style={{ marginBottom: 14 }}>
        <button type="button" className="button button-quiet" onClick={onBack}>
          <ArrowLeft size={14} />
          <span>Back to People</span>
        </button>
        {isAdmin && <UndoPeople />}
      </div>

      <div className="person-detail-header">
        <div className="row" style={{ gap: 14, flexWrap: 'wrap' }}>
          <PersonAvatar person={person} size={64} />
          <div>
            <div className="row" style={{ gap: 8, flexWrap: 'wrap' }}>
              <h1 style={{ margin: 0, fontSize: 19 }}>{person.name || 'Unnamed'}</h1>
              {person.is_pinned && <Badge tone="info">Pinned</Badge>}
              {person.is_hidden && <Badge tone="warn">Hidden</Badge>}
            </div>
            <div className="view-subtitle" style={{ marginTop: 4 }}>
              {plural(person.face_count, 'face')}
              {!loading && !error && ` · ${totalCount.toLocaleString()} shown`}
            </div>
            {(hasVersions || showVersions) && (
              <label className="person-version-toggle">
                <input
                  type="checkbox"
                  checked={showVersions}
                  onChange={(event) => setShowVersions(event.target.checked)}
                />
                Show all matching versions
              </label>
            )}
          </div>
        </div>

        {isAdmin && (
          <div className="row" style={{ gap: 8, flexWrap: 'wrap' }}>
            <PersonNameForm
              person={person}
              saving={savingMeta}
              onSave={(name) => void handleSaveName(name)}
            />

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

      {isAdmin && !person.is_hidden && !!person.name?.trim() && (
        <Lookalikes
          key={`${person.id}:${person.updated_at_ms}`}
          person={person}
          onMerged={(updated) => {
            onPersonUpdated(updated);
            setReload((value) => value + 1);
          }}
        />
      )}

      {error && (
        <div className="error-banner error-banner-dismissible" role="alert">
          <span>{error}</span>
          <button type="button" className="button" onClick={() => setReload((value) => value + 1)}>
            Retry
          </button>
        </div>
      )}

      {loading ? (
        <div className="view-loading" role="status">
          Loading photos…
        </div>
      ) : error ? null : assets && totalCount > 0 ? (
        // Grouping versions changes browsing only. Trash must still act
        // on the selected image, including when another version has no match.
        <JustifiedTimeline
          stacksCollapsed={false}
          assets={assets}
          hasMore={false}
          onAssetUpdated={handleAssetUpdated}
          onAssetsUpdated={applyChanges}
          onAssetsTrashed={handleAssetsTrashed}
        />
      ) : (
        <EmptyState
          icon={<Users size={28} strokeWidth={1.3} />}
          title="No visible assets for this person"
        />
      )}
    </div>
  );
};

/** Card event handlers; stable across renders (they read the People view's latest state). */
interface PersonCardHandlers {
  open: (personId: string) => void;
  toggleMerge: (personId: string) => void;
  startRename: (person: PersonSummary) => void;
  cancelRename: () => void;
  setRenameText: (text: string) => void;
  submitRename: (event: React.FormEvent, personId: string) => void;
  toggleFlag: (person: PersonSummary, field: 'is_pinned' | 'is_hidden') => Promise<void>;
}

interface PersonCardProps {
  person: PersonSummary;
  isAdmin: boolean;
  mergeMode: boolean;
  isMergeSelected: boolean;
  isRenaming: boolean;
  /** The rename box's text; only the card being renamed gets it (others get ''). */
  renameText: string;
  savingRename: boolean;
  handlers: PersonCardHandlers;
}

/**
 * One person in the People grid; re-renders only when its own props change, so typing a new
 * name or ticking one card doesn't redraw the hundreds of others.
 */
const PersonCard = React.memo(function PersonCard({
  person,
  isAdmin,
  mergeMode,
  isMergeSelected,
  isRenaming,
  renameText,
  savingRename,
  handlers,
}: PersonCardProps) {
  const label = person.name || 'Unnamed';
  return (
    <div
      className={`person-card${isMergeSelected ? ' is-selected' : ''}`}
      data-person-id={person.id}
      onContextMenu={(e) =>
        openContextMenu(e, [
          {
            id: 'person-open',
            label: 'View Photos',
            icon: <Eye size={14} />,
            onSelect: () => handlers.open(person.id),
          },
          ...(isAdmin
            ? [
                {
                  id: 'person-rename',
                  label: 'Rename Person',
                  icon: <Pencil size={14} />,
                  onSelect: () => handlers.startRename(person),
                },
                {
                  id: 'person-pin',
                  label: person.is_pinned ? 'Unpin Person' : 'Pin to Top',
                  icon: <Pin size={14} />,
                  onSelect: () => handlers.toggleFlag(person, 'is_pinned'),
                },
                {
                  id: 'person-hide',
                  label: person.is_hidden ? 'Unhide Person' : 'Hide Person',
                  icon: person.is_hidden ? <Eye size={14} /> : <EyeOff size={14} />,
                  onSelect: () => handlers.toggleFlag(person, 'is_hidden'),
                },
              ]
            : []),
        ])
      }
    >
      <PersonAvatar person={person} />

      {isRenaming ? (
        <form
          className="stack"
          style={{ width: '100%' }}
          onClick={(e) => e.stopPropagation()}
          onSubmit={(e) => handlers.submitRename(e, person.id)}
        >
          <input
            aria-label={`Rename ${label}`}
            className="text-input"
            type="text"
            value={renameText}
            autoFocus
            onChange={(e) => handlers.setRenameText(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Escape') {
                e.preventDefault();
                e.stopPropagation();
                handlers.cancelRename();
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
                handlers.cancelRename();
              }}
            >
              <X size={12} />
            </button>
          </div>
        </form>
      ) : (
        <button
          type="button"
          className="person-open"
          aria-pressed={mergeMode ? isMergeSelected : undefined}
          aria-description={plural(person.face_count, 'face')}
          onClick={() => (mergeMode ? handlers.toggleMerge(person.id) : handlers.open(person.id))}
        >
          <strong>{label}</strong>
        </button>
      )}

      <div className="view-subtitle" style={{ marginTop: 0 }}>
        {plural(person.face_count, 'face')}
      </div>

      <div className="row" style={{ gap: 4, flexWrap: 'wrap', justifyContent: 'center' }}>
        {person.is_pinned && <Badge tone="info">Pinned</Badge>}
        {person.is_hidden && <Badge tone="warn">Hidden</Badge>}
      </div>

      {isAdmin && !mergeMode && !isRenaming && (
        <div className="row person-actions">
          <button
            type="button"
            className="button button-quiet"
            aria-label="Rename"
            title={`Rename ${label}`}
            onClick={(e) => {
              e.stopPropagation();
              handlers.startRename(person);
            }}
          >
            <Pencil size={14} />
            <span>Rename</span>
          </button>
          <button
            type="button"
            className="button button-quiet"
            title={person.is_pinned ? 'Unpin' : 'Pin'}
            aria-label={person.is_pinned ? `Unpin ${label}` : `Pin ${label}`}
            onClick={(e) => {
              e.stopPropagation();
              void handlers.toggleFlag(person, 'is_pinned');
            }}
          >
            <Pin size={14} />
          </button>
          <button
            type="button"
            className="button button-quiet"
            title={person.is_hidden ? 'Unhide' : 'Hide'}
            aria-label={person.is_hidden ? `Unhide ${label}` : `Hide ${label}`}
            onClick={(e) => {
              e.stopPropagation();
              void handlers.toggleFlag(person, 'is_hidden');
            }}
          >
            {person.is_hidden ? <Eye size={14} /> : <EyeOff size={14} />}
          </button>
        </div>
      )}
    </div>
  );
});

/** Smallest card width, and the gap between cards (as in the stylesheet). */
const CARD_MIN_WIDTH = 168;
const CARD_MIN_WIDTH_NARROW = 136;
const CARD_GAP = 14;
/** Card height without badges; admin cards have a row of Rename / Pin / Hide buttons. */
const CARD_HEIGHT = 176;
const CARD_HEIGHT_WITH_ACTIONS = 212;
/** Rows drawn when the scroll area has no size yet. */
const FALLBACK_ROWS = 20;

/** Cards across for a grid `width` px wide (the stylesheet's `auto-fill` rule). */
export function peopleGridColumns(width: number, narrow: boolean): number {
  const min = narrow ? CARD_MIN_WIDTH_NARROW : CARD_MIN_WIDTH;
  return Math.max(1, Math.floor((width + CARD_GAP) / (min + CARD_GAP)));
}

/**
 * The People grid, drawn a row at a time as it scrolls into view: a library can have thousands
 * of people, and drawing every card (with its face picture) made the page slow and heavy.
 */
const PeopleGrid: React.FC<{
  people: PersonSummary[];
  withActions: boolean;
  renderCard: (person: PersonSummary) => React.ReactNode;
}> = ({ people, withActions, renderCard }) => {
  const containerRef = useRef<HTMLDivElement | null>(null);
  const [width, setWidth] = useState(960);
  const [narrow, setNarrow] = useState(
    () =>
      typeof window !== 'undefined' && window.matchMedia?.('(max-width: 767px)').matches === true,
  );
  const getScrollElement = useCallback((): HTMLElement | null => {
    const el = containerRef.current;
    if (!el) return null;
    return (el.closest('.content-viewport') as HTMLElement | null) ?? el;
  }, []);

  // Width (for the number of columns) and the distance from the top of the scroll area.
  const [scrollMargin, setScrollMargin] = useState(0);
  useLayoutEffect(() => {
    const el = containerRef.current;
    if (!el) return;
    const scroller = getScrollElement();
    const measure = () => {
      if (el.clientWidth > 0) setWidth(el.clientWidth);
      setNarrow(window.matchMedia?.('(max-width: 767px)').matches === true);
      if (scroller && scroller !== el) {
        const offset =
          el.getBoundingClientRect().top -
          scroller.getBoundingClientRect().top +
          scroller.scrollTop;
        setScrollMargin((prev) => (Math.abs(prev - offset) > 0.5 ? Math.max(0, offset) : prev));
      }
    };
    measure();
    if (typeof ResizeObserver === 'undefined') return;
    const observer = new ResizeObserver(measure);
    observer.observe(el);
    if (el.parentElement) observer.observe(el.parentElement);
    const view = el.closest('.people-view');
    if (view) observer.observe(view);
    return () => observer.disconnect();
  }, [getScrollElement]);

  const columns = peopleGridColumns(width, narrow);
  const rowCount = Math.ceil(people.length / columns);
  const rowHeight = (withActions ? CARD_HEIGHT_WITH_ACTIONS : CARD_HEIGHT) + CARD_GAP;
  const virtualizer = useVirtualizer({
    count: rowCount,
    getScrollElement,
    scrollMargin,
    estimateSize: () => rowHeight,
    overscan: 3,
    initialRect: { width: 960, height: 800 },
  });
  useLayoutEffect(() => {
    virtualizer.measure();
  }, [virtualizer, columns, rowHeight]);

  const rowsOnScreen = virtualizer.getVirtualItems();
  // Before the scroll area has a size (as in tests), the first rows are drawn in place.
  if (rowsOnScreen.length === 0 && rowCount > 0) {
    return (
      <div ref={containerRef} className="people-grid-virtual">
        {Array.from({ length: Math.min(rowCount, FALLBACK_ROWS) }, (_, index) => (
          <div
            key={index}
            className="people-grid-row"
            style={{ gridTemplateColumns: `repeat(${columns}, minmax(0, 1fr))` }}
          >
            {people.slice(index * columns, (index + 1) * columns).map(renderCard)}
          </div>
        ))}
      </div>
    );
  }

  return (
    <div
      ref={containerRef}
      className="people-grid-virtual"
      style={{ height: virtualizer.getTotalSize(), position: 'relative' }}
    >
      {rowsOnScreen.map((row) => (
        <div
          key={row.key}
          data-index={row.index}
          ref={virtualizer.measureElement}
          className="people-grid-row"
          style={{
            position: 'absolute',
            top: 0,
            left: 0,
            width: '100%',
            transform: `translateY(${row.start - scrollMargin}px)`,
            gridTemplateColumns: `repeat(${columns}, minmax(0, 1fr))`,
          }}
        >
          {people.slice(row.index * columns, (row.index + 1) * columns).map(renderCard)}
        </div>
      ))}
    </div>
  );
};

/**
 * `next`, reusing the objects (and the whole array) of `prev` that didn't change, so a refresh
 * that finds nothing new doesn't redraw every person card.
 */
export function reuseUnchangedPeople(
  prev: PersonSummary[],
  next: PersonSummary[],
): PersonSummary[] {
  if (prev.length === 0) return next;
  const byId = new Map(prev.map((p) => [p.id, p]));
  let allSame = prev.length === next.length;
  const merged = next.map((p, i) => {
    const old = byId.get(p.id);
    const same =
      old !== undefined &&
      Object.keys(old).length === Object.keys(p).length &&
      (Object.keys(p) as Array<keyof PersonSummary>).every((k) => old[k] === p[k]);
    if (!same || prev[i] !== old) allSame = false;
    return same ? old : p;
  });
  return allSame ? prev : merged;
}

/** The grid card of a person, for querySelector. */
const personCardSelector = (personId: string) =>
  `[data-person-id="${personId.replace(/["\\]/g, '\\$&')}"]`;

/** Fallback for older servers without stack-aware People sections. */
const MIN_PERSON_FACES = 6;

/** The people list as last shown, so coming back to People draws instantly while it refreshes. */
type PageInfo = Omit<import('../../types/api').PersonListResponse, 'items'>;
let lastPeople: {
  key: string;
  revision: number;
  trashRevision: number;
  items: PersonSummary[];
  info: PageInfo;
} | null = null;

onProfileReset(() => {
  lastPeople = null;
});

export const PeopleView: React.FC<{ onMergeModeChange?: (active: boolean) => void }> = ({
  onMergeModeChange,
}) => {
  const user = useAppStore((s) => s.user);
  const searchQuery = useAppStore((s) => s.searchQuery);
  const setActiveNav = useAppStore((s) => s.setActiveNav);
  const reviewMatches = () => {
    useCleanupTab.getState().setTab('people');
    setActiveNav('duplicates');
  };
  const libraryRevision = useAppStore((s) => s.libraryRevision);
  const isAdmin = user?.role === 'admin';

  // Only reused while nothing in the library changed since (a merge or trash elsewhere would
  // otherwise show stale groups that then reshuffle).
  const remembered =
    !searchQuery.trim() &&
    lastPeople?.key === (user?.id ?? '') &&
    lastPeople.revision === libraryRevision &&
    lastPeople.trashRevision === assetsTrashedRevision()
      ? lastPeople
      : null;
  const [items, setItems] = useState<PersonSummary[]>(() => remembered?.items ?? []);
  const [loading, setLoading] = useState(() => !remembered);
  const [error, setError] = useState<{ message: string; cursor?: string } | null>(null);
  const [section, setSection] = useState<'people' | 'discover' | 'hidden'>('people');
  const [info, setInfo] = useState<PageInfo>(remembered?.info ?? {});
  const [loadedQuery, setLoadedQuery] = useState('');
  const [paging, setPaging] = useState(false);
  const [showHidden, setShowHidden] = useState(false);
  const [showSingleStack, setShowSingleStack] = useState(false);
  const [showSmallGroups, setShowSmallGroups] = useState(false);

  const [selectedPersonId, setSelectedPersonId] = useState<string | null>(null);
  const [selectedPersonSnapshot, setSelectedPersonSnapshot] = useState<PersonSummary | null>(null);

  // Admin inline card rename state
  const [renamingId, setRenamingId] = useState<string | null>(null);
  const [renameText, setRenameText] = useState('');
  const [savingRename, setSavingRename] = useState(false);
  const { reviewName, nameDialog } = useNameReview(selectedPersonId ?? renamingId);

  // Admin merge mode state
  const [mergeMode, setMergeMode] = useState(false);
  useLayoutEffect(() => {
    if (!mergeMode || !onMergeModeChange) return;
    onMergeModeChange(true);
    return () => onMergeModeChange(false);
  }, [mergeMode, onMergeModeChange]);
  // Keep the exact version reviewed, even when a search hides its card.
  const [mergeSelection, setMergeSelection] = useState<PersonSummary[]>([]);
  const mergeSelectedSet = useMemo(
    () => new Set(mergeSelection.map((person) => person.id)),
    [mergeSelection],
  );
  // Where the People grid was scrolled to when a person was opened, and where that person's
  // card sat on screen (rows are drawn as they scroll into view and first placed at about the
  // right height, so the card itself is the exact place to come back to).
  const gridScrollRef = useRef<{ top: number; personId: string | null; offset: number }>({
    top: 0,
    personId: null,
    offset: 0,
  });
  const [mergeTargetId, setMergeTargetId] = useState<string>('');
  const [merging, setMerging] = useState(false);

  // Admin clustering state
  const [clustering, setClustering] = useState(false);
  const listRequest = useRef<AbortController | null>(null);
  const query = personLookupKey(searchQuery);
  const requestedSection =
    section === 'hidden'
      ? 'hidden'
      : mergeMode || showSmallGroups || query
        ? 'all'
        : section === 'discover' && !showSingleStack
          ? 'recurring'
          : section;
  const key = JSON.stringify([user?.id, requestedSection, query]);
  const loaded = useRef(remembered ? key : '');
  const depth = useRef(items.length);
  useLayoutEffect(() => {
    depth.current = items.length;
  }, [items.length]);
  const load = useCallback(
    async (cursor?: string) => {
      listRequest.current?.abort();
      const controller = new AbortController();
      listRequest.current = controller;
      const { signal } = controller;
      const revision = useAppStore.getState().libraryRevision;
      const refreshing = !cursor && loaded.current === key;
      if (cursor || refreshing) setPaging(true);
      else {
        setItems([]);
        setInfo({});
        setLoading(true);
      }
      setError(null);
      try {
        // A rename, pin, rescan or undo can reorder the list. Keep the
        // current depth and replace the refreshed rows together to avoid a
        // temporary jump back to page one or duplicate cards at the boundary.
        const target = refreshing ? depth.current : 0;
        const page: PersonSummary[] = [];
        const ids = new Set<string>();
        let next = cursor;
        let metadata: PageInfo = {};
        do {
          const { items: chunk, ...counts } = await listPeople({
            section: requestedSection,
            signal,
            limit: Math.min(500, Math.max(100, target - page.length)),
            q: query,
            cursor: next,
            ...(requestedSection === 'hidden' && isAdmin ? { include_hidden: true } : {}),
          });
          if (signal.aborted) return;
          metadata = counts;
          const before = page.length;
          for (const item of chunk) {
            if (ids.has(item.id)) continue;
            page.push(item);
            ids.add(item.id);
          }
          if (page.length === before || counts.next_cursor === next) break;
          next = counts.next_cursor ?? undefined;
        } while (next && page.length < target);
        loaded.current = key;
        setLoadedQuery(query);
        setInfo(metadata);
        setItems((prev) => {
          if (!cursor) return reuseUnchangedPeople(prev, page);
          const seen = new Set(prev.map((p) => p.id));
          return [...prev, ...page.filter((p) => !seen.has(p.id))];
        });
        if (!cursor && requestedSection === 'people' && !query && page.length <= 100) {
          lastPeople = {
            key: user?.id ?? '',
            revision,
            trashRevision: assetsTrashedRevision(),
            items: page,
            info: metadata,
          };
        }
      } catch (err) {
        if (!signal.aborted) setError({ message: errorMessage(err), cursor });
      } finally {
        if (!signal.aborted) {
          setLoading(false);
          setPaging(false);
        }
      }
    },
    [isAdmin, key, query, requestedSection, user?.id],
  );
  useEffect(() => {
    if (query && loaded.current !== key) setError(null);
    const timer = query ? window.setTimeout(() => void load(), 180) : undefined;
    if (!query) void load();
    return () => {
      listRequest.current?.abort();
      window.clearTimeout(timer);
    };
  }, [load, query, key, libraryRevision]);
  useEffect(() => observeAssetsTrashed(() => void load()), [load]);

  // "These look like the same person" suggestions (admins only, since merging is admin-only).
  const [matchCount, setMatchCount] = useState(0);
  const menu = useActionMenu();
  const suggestionRequest = useRef<AbortController | null>(null);
  const loadSuggestions = useCallback(async () => {
    if (!isAdmin) return;
    suggestionRequest.current?.abort();
    const controller = new AbortController();
    suggestionRequest.current = controller;
    const { signal } = controller;
    try {
      const count = await getCachedMatchCount(signal);
      if (!signal.aborted) setMatchCount(count);
    } catch {
      if (!signal.aborted) setMatchCount(0);
    }
  }, [isAdmin]);
  useEffect(() => {
    void loadSuggestions();
    return () => {
      suggestionRequest.current?.abort();
    };
  }, [loadSuggestions, libraryRevision]);

  // A person's page opens at the top; "Back to People" returns to where the grid was.
  useLayoutEffect(() => {
    const viewport = document.querySelector('.content-viewport');
    if (!viewport) return;
    if (selectedPersonId) {
      viewport.scrollTop = 0;
      return;
    }
    const saved = gridScrollRef.current;
    viewport.scrollTop = saved.top;
    const card = saved.personId ? viewport.querySelector(personCardSelector(saved.personId)) : null;
    if (card) {
      const offset = card.getBoundingClientRect().top - viewport.getBoundingClientRect().top;
      if (Math.abs(offset - saved.offset) >= 1) viewport.scrollTop += offset - saved.offset;
    }
  }, [selectedPersonId]);
  const openPerson = (personId: string) => {
    const viewport = document.querySelector('.content-viewport');
    const card = viewport?.querySelector(personCardSelector(personId));
    gridScrollRef.current = {
      top: viewport?.scrollTop ?? 0,
      personId: card ? personId : null,
      offset:
        card && viewport
          ? card.getBoundingClientRect().top - viewport.getBoundingClientRect().top
          : 0,
    };
    setSelectedPersonId(personId);
  };

  useEffect(() => {
    if (!mergeMode || merging) return;
    const layer = pushEscapeLayer();
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape' && isTopEscapeLayer(layer)) {
        event.preventDefault();
        event.stopPropagation();
        setMergeMode(false);
        setMergeSelection([]);
        setMergeTargetId('');
      }
    };
    document.addEventListener('keydown', onKeyDown);
    return () => {
      document.removeEventListener('keydown', onKeyDown);
      popEscapeLayer(layer);
    };
  }, [mergeMode, merging]);

  const selectedPersonFromList = selectedPersonId
    ? (items.find((p) => p.id === selectedPersonId) ?? null)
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

  const handlePersonUpdated = useCallback((updated: PersonSummary) => {
    setItems((prev) => prev.map((p) => (p.id === updated.id ? updated : p)));
    setSelectedPersonSnapshot((prev) => (prev?.id === updated.id ? updated : prev));
    useAppStore.getState().bumpLibraryRevision();
  }, []);

  // Card handlers read the latest state through a ref, so cards keep the same handlers and
  // only redraw when their own person, selection or rename state changes.
  const cardHandlersRef = useRef<PersonCardHandlers | null>(null);
  const cardHandlers = useMemo<PersonCardHandlers>(
    () => ({
      open: (personId) => cardHandlersRef.current!.open(personId),
      toggleMerge: (personId) => cardHandlersRef.current!.toggleMerge(personId),
      startRename: (person) => cardHandlersRef.current!.startRename(person),
      cancelRename: () => cardHandlersRef.current!.cancelRename(),
      setRenameText: (text) => cardHandlersRef.current!.setRenameText(text),
      submitRename: (event, personId) => cardHandlersRef.current!.submitRename(event, personId),
      toggleFlag: (person, field) => cardHandlersRef.current!.toggleFlag(person, field),
    }),
    [],
  );
  if (selectedPerson) {
    return (
      <PersonDetail
        key={selectedPerson.id}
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
    if (!isAdmin || merging) return;
    setRenamingId(null);
    setMergeMode((prev) => !prev);
    setMergeSelection([]);
    setMergeTargetId('');
  };

  const toggleMergeSelect = (personId: string) => {
    if (merging) return;
    const person = items.find((p) => p.id === personId);
    const next = mergeSelectedSet.has(personId)
      ? mergeSelection.filter((p) => p.id !== personId)
      : person
        ? [...mergeSelection, person]
        : mergeSelection;
    setMergeSelection(next);
    if (!next.some((p) => p.id === mergeTargetId)) setMergeTargetId(next[0]?.id ?? '');
  };

  const handleMergeSubmit = async () => {
    if (!isAdmin || merging || mergeSelection.length < 2) return;
    const target = mergeSelection.find((p) => p.id === mergeTargetId);
    if (!target) return;
    const names = new Set(mergeSelection.map((p) => personLookupKey(p.name ?? '')).filter(Boolean));
    try {
      if (names.size > 1) {
        const label = target.name?.trim();
        const result = label
          ? `The combined profile will be named “${label}”.`
          : 'The unnamed profile will take the name of the largest named group.';
        const confirmed = await confirmAction(
          'Merge profiles with different names?',
          'Merge profiles',
          `${result} The other names will be removed. You can undo the merge in People.`,
          'primary',
        );
        if (!confirmed) return;
      }
      // Keep the trigger focusable until the confirmation returns.
      setMerging(true);
      const res = await mergePeople({
        source_person_ids: mergeSelection.filter((p) => p.id !== target.id).map((p) => p.id),
        target_person_id: target.id,
        expected_versions: Object.fromEntries(mergeSelection.map((p) => [p.id, p.updated_at_ms])),
      });
      notifySuccess(
        `Merged ${plural(res.merged_faces, 'face')} into ${res.person.name || 'Unnamed'}`,
      );
      // Other views (Same person?, people pages, counts) must drop the merged-away groups.
      useAppStore.getState().bumpLibraryRevision();
      setMergeMode(false);
      setMergeSelection([]);
      setMergeTargetId('');
    } catch (err) {
      if (err instanceof ApiClientError && err.status === 409) {
        setMergeSelection([]);
        setMergeTargetId('');
        useAppStore.getState().bumpLibraryRevision();
      }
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
      await load();
    } catch (err) {
      notifyError(err, 'Face clustering failed');
    } finally {
      setClustering(false);
    }
  };

  const handleInlineRenameSubmit = async (event: React.FormEvent, personId: string) => {
    event.preventDefault();
    event.stopPropagation();
    const source = items.find((item) => item.id === personId);
    if (!source || !isAdmin || savingRename) return;
    setSavingRename(true);
    try {
      const merged = await reviewName(source, renameText);
      if (merged === 'cancel') return;
      if (merged !== 'separate') {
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

  const handleCardToggleFlag = async (person: PersonSummary, field: 'is_pinned' | 'is_hidden') => {
    if (!isAdmin) return;
    try {
      const updated = await updatePerson(person.id, { [field]: !person[field] });
      handlePersonUpdated(updated);
    } catch (err) {
      notifyError(err, 'Could not update person');
    }
  };

  // Unnamed groups with only a couple of faces are mostly the same people seen from another
  // angle or in poor light; keep them out of the way unless asked for (or searched by name).
  const isSmallGroup = (p: (typeof items)[number]) =>
    !p.name && !p.is_pinned && p.face_count < MIN_PERSON_FACES;
  const smallGroupCount =
    info.small_count ?? items.filter((p) => !p.is_hidden && isSmallGroup(p)).length;
  const visible = items.filter((p) => {
    if (section === 'hidden' ? !p.is_hidden : p.is_hidden) return false;
    if (query) return personLookupKey(p.name ?? 'Unnamed').includes(query);
    if (mergeMode || section === 'hidden') return true;
    if (section === 'discover') {
      // A single stack can have many faces. Only the server knows how
      // many independent photos the profile spans in this user's folders.
      return info.small_count != null || isSmallGroup(p);
    }
    return showSmallGroups || !isSmallGroup(p);
  });
  cardHandlersRef.current = {
    open: openPerson,
    toggleMerge: toggleMergeSelect,
    startRename: (person) => {
      setRenamingId(person.id);
      setRenameText(person.name ?? '');
    },
    cancelRename: () => setRenamingId(null),
    setRenameText,
    submitRename: (event, personId) => void handleInlineRenameSubmit(event, personId),
    toggleFlag: handleCardToggleFlag,
  };

  const renderCard = (person: PersonSummary) => {
    const isRenaming = isAdmin && renamingId === person.id;
    return (
      <PersonCard
        key={person.id}
        person={person}
        isAdmin={isAdmin}
        mergeMode={mergeMode}
        isMergeSelected={mergeMode && mergeSelectedSet.has(person.id)}
        isRenaming={isRenaming}
        renameText={isRenaming ? renameText : ''}
        savingRename={isRenaming && savingRename}
        handlers={cardHandlers}
      />
    );
  };

  // During the search debounce we can show local name matches, but a count,
  // empty result or pagination cursor still belongs to the previous query.
  const pendingNames = !!query && loadedQuery !== query && !error;
  const switchTo = (next: typeof section) => {
    useAppStore.getState().setSearchQuery('');
    setSection(next);
    setShowHidden(next === 'hidden');
    setShowSmallGroups(false);
    setError(null);
  };
  return (
    <div className="people-view">
      {nameDialog}
      <ViewHeader
        title="People"
        subtitle={
          pendingNames || ((loading || error) && items.length === 0)
            ? '\u00A0'
            : `${plural(info.total_count ?? visible.length, 'person', 'people')} visible in your allowed folders`
        }
        actions={
          isAdmin ? (
            <>
              {/* In the header (not above the grid) so it can appear after the people load
                  without pushing the grid down. */}
              {!mergeMode && !query && matchCount > 0 && (
                <button
                  type="button"
                  className="button"
                  title="Some people may also appear under another group"
                  onClick={reviewMatches}
                >
                  <Users size={14} />
                  <span>{plural(matchCount, 'match', 'matches')} to check</span>
                </button>
              )}
              {!mergeMode && (
                <button
                  type="button"
                  className="button people-merge-shortcut"
                  onClick={handleToggleMergeMode}
                >
                  <GitMerge size={14} aria-hidden="true" />
                  <span>Merge people</span>
                </button>
              )}
              <div className="people-menu-wrap">
                <button
                  type="button"
                  className="button"
                  aria-label="More people options"
                  {...menu.triggerProps}
                >
                  <MoreHorizontal size={15} />
                </button>
                {menu.open && (
                  <div
                    className="people-menu"
                    id={menu.menuId}
                    role="menu"
                    aria-label="People options"
                  >
                    <button
                      type="button"
                      role="menuitem"
                      tabIndex={-1}
                      onClick={() => {
                        menu.close();
                        handleToggleMergeMode();
                      }}
                    >
                      <GitMerge size={14} />
                      <span>{mergeMode ? 'Exit merge' : 'Merge people'}</span>
                    </button>
                    <button
                      type="button"
                      role="menuitem"
                      tabIndex={-1}
                      disabled={clustering}
                      onClick={() => {
                        menu.close();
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
                      tabIndex={-1}
                      aria-checked={showHidden}
                      onClick={() => {
                        menu.close();
                        switchTo(showHidden ? 'people' : 'hidden');
                      }}
                    >
                      {showHidden ? <Check size={14} /> : <span className="people-menu-check" />}
                      <span>Show hidden people</span>
                    </button>
                    {section === 'people' && smallGroupCount > 0 && (
                      <button
                        type="button"
                        role="menuitemcheckbox"
                        tabIndex={-1}
                        aria-checked={showSmallGroups}
                        title="Include groups from Discover in People"
                        onClick={() => {
                          menu.close();
                          setShowSmallGroups((v) => !v);
                        }}
                      >
                        {showSmallGroups ? (
                          <Check size={14} />
                        ) : (
                          <span className="people-menu-check" />
                        )}
                        <span>Show {plural(smallGroupCount, 'small group')}</span>
                      </button>
                    )}
                  </div>
                )}
              </div>
            </>
          ) : undefined
        }
      />

      {!mergeMode && (
        <>
          <div
            className="people-sections row"
            style={{ gap: 6, flexWrap: 'wrap', marginBottom: 14 }}
          >
            <button
              className="button"
              aria-pressed={section === 'people'}
              onClick={() => switchTo('people')}
            >
              People
            </button>
            <button
              className="button"
              aria-pressed={section === 'discover'}
              onClick={() => switchTo('discover')}
            >
              Discover
            </button>
            {isAdmin && (
              <>
                <button className="button" onClick={reviewMatches}>
                  Review
                </button>
                <button
                  className="button"
                  aria-pressed={section === 'hidden'}
                  onClick={() => switchTo('hidden')}
                >
                  Hidden
                </button>
                <UndoPeople />
              </>
            )}
          </div>
          {isAdmin && section === 'people' && !query && (
            <div className="people-maintenance">
              <RebuildPeople key={libraryRevision} items={items} onReview={reviewMatches} />
              <RepeatedAssignments />
            </div>
          )}
        </>
      )}
      {!mergeMode && section === 'discover' && !query && (
        <div className="discover-choices">
          <p className="view-subtitle">
            {isAdmin ? 'Name or pin someone to move them to People. ' : ''}
            Copies, stacked versions and a continuous camera burst each count as one appearance.
          </p>
          <label>
            <input
              type="checkbox"
              checked={showSingleStack}
              onChange={(e) => setShowSingleStack(e.target.checked)}
            />
            Include groups from just one photo or burst
            {!showSingleStack &&
            !loading &&
            info.total_count != null &&
            smallGroupCount > info.total_count
              ? ` (${(smallGroupCount - info.total_count).toLocaleString()})`
              : ''}
          </label>
        </div>
      )}
      {isAdmin && mergeMode && (
        <div className="person-merge-bar" role="region" aria-label="Merge people">
          <span className="person-merge-hint" role="status">
            {mergeSelection.length < 2
              ? `Select at least 2 people (${mergeSelection.length} selected)`
              : `${mergeSelection.length} selected. Choose the profile to keep.`}
          </span>
          <div className="row" style={{ gap: 8 }}>
            <button
              type="button"
              className="button button-primary"
              disabled={mergeSelection.length < 2 || merging}
              onClick={() => void handleMergeSubmit()}
            >
              {merging ? 'Merging…' : 'Merge Selected'}
            </button>
            <button
              type="button"
              className="button"
              disabled={merging}
              onClick={handleToggleMergeMode}
            >
              Cancel
            </button>
          </div>
          {mergeSelection.length > 0 && (
            <div className="merge-choices" role="group" aria-label="Selected profiles" tabIndex={0}>
              {mergeSelection.map((person, i) => {
                const name = person.name || 'Unnamed';
                return (
                  <div
                    key={person.id}
                    className="merge-choice"
                    onFocus={(e) => {
                      // Keep the whole choice visible on keyboard navigation. Moving
                      // a button between pointer down and up can swallow its click.
                      if (e.target.matches(':focus-visible')) {
                        e.currentTarget.scrollIntoView?.({ block: 'nearest', inline: 'nearest' });
                      }
                    }}
                  >
                    <div aria-hidden="true">
                      <PersonAvatar person={person} size={36} />
                    </div>
                    <label>
                      <input
                        type="radio"
                        name="merge-target"
                        checked={mergeTargetId === person.id}
                        aria-label={`Keep ${name}, profile ${i + 1}`}
                        disabled={merging}
                        onChange={(e) => {
                          setMergeTargetId(person.id);
                          // WebKit can move a radio with the arrow keys without
                          // matching :focus-visible. Selection follows pointer up.
                          e.currentTarget.closest('.merge-choice')?.scrollIntoView?.({
                            block: 'nearest',
                            inline: 'nearest',
                          });
                        }}
                      />
                      <span>
                        <strong title={name}>{name}</strong>
                        <small>{plural(person.face_count, 'face')}</small>
                      </span>
                    </label>
                    <button
                      type="button"
                      className="button button-quiet"
                      aria-label={`Remove ${name} from selection, profile ${i + 1}`}
                      disabled={merging}
                      onClick={() => toggleMergeSelect(person.id)}
                    >
                      <X size={15} aria-hidden="true" />
                    </button>
                  </div>
                );
              })}
            </div>
          )}
        </div>
      )}

      {error && (
        <div className="error-banner error-banner-dismissible" role="alert">
          <span>{error.message}</span>
          <button type="button" className="button" onClick={() => void load(error.cursor)}>
            Retry
          </button>
        </div>
      )}

      {loading || (pendingNames && !visible.length) ? (
        <div className="view-loading" role="status">
          Loading people…
        </div>
      ) : error && !visible.length ? null : visible.length > 0 ? (
        <div className="people-grid-page">
          <PeopleGrid
            people={visible}
            withActions={isAdmin && !mergeMode}
            renderCard={renderCard}
          />
          {info.next_cursor && !pendingNames && !error?.cursor && (
            <button
              type="button"
              className="button"
              disabled={paging}
              onClick={() => void load(info.next_cursor ?? undefined)}
            >
              {paging ? 'Loading…' : 'Show more people'}
            </button>
          )}
        </div>
      ) : !query && ((info.visible_count ?? items.length) > 0 || section !== 'people') ? (
        <EmptyState
          icon={<Users size={28} />}
          title={
            section === 'discover'
              ? !showSingleStack && smallGroupCount > 0
                ? 'Only groups from one appearance remain'
                : 'No new faces to review'
              : section === 'hidden'
                ? 'No hidden people'
                : 'No established people yet'
          }
          description={
            section === 'people'
              ? isAdmin
                ? 'Name or pin someone in Discover to add them here. Groups with six separate appearances also show up here.'
                : 'People with a name, a pin or six separate appearances show up here. You can browse smaller groups in Discover.'
              : section === 'discover' && !showSingleStack && smallGroupCount > 0
                ? 'Use the checkbox above to include people seen just once.'
                : 'New groups appear here when available.'
          }
        />
      ) : searchQuery.trim() ? (
        <EmptyState
          icon={<Users size={28} strokeWidth={1.3} />}
          title={`No people match "${searchQuery.trim()}"`}
          description="Try another name."
        />
      ) : (
        <EmptyState
          icon={<Users size={28} strokeWidth={1.3} />}
          title="No people clustered yet"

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
