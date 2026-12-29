import { plural } from '../lib/format';
import { personLookupKey } from '../lib/personNames';
import { useEffect, useRef, useState } from 'react';
import {
  ApiClientError,
  getAssignmentConflicts,
  type AssignmentConflict,
  skipPeopleUndo,
  dismissMergeSuggestion,
  faceThumbUrl,
  getFaces,
  getPeopleHistory,
  getSampleFaces,
  listPeople,
  reassignFace,
  undoPeople,
  updatePerson,
  previewPeople,
  rebuildPeople,
  type DetectedFace,
} from '../lib/api';
import { PersonAvatar } from './PersonAvatar';
import { usePeoplePage } from './usePeoplePage';
import { notifyError, notifySuccess } from '../store/feedback';
import { useAppStore } from '../store/useAppStore';
import type { PersonSummary } from '../types/api';

function changed() {
  useAppStore.getState().bumpLibraryRevision();
}

function staleAssignment(err: unknown) {
  return err instanceof ApiClientError && (err.status === 404 || err.status === 409);
}

export function UndoPeople({ onUndo, disabled }: { onUndo?: () => void; disabled?: boolean } = {}) {
  const [stale, setStale] = useState<number>();
  const [last, setLast] = useState<[number, string] | null>(null);
  const [busy, setBusy] = useState(false);
  const revision = useAppStore((s) => s.libraryRevision);
  const [retry, setRetry] = useState(0);
  useEffect(() => {
    const request = new AbortController();
    void getPeopleHistory(request.signal)
      .then((res) => {
        if (!request.signal.aborted) setLast(Array.isArray(res) ? res : null);
      })
      .catch(() => {
        if (!request.signal.aborted) setLast(null);
      });
    return () => request.abort();
  }, [revision, retry]);
  if (!last) return null;
  if (stale === last[0]) {
    return (
      <div className="row" role="status">
        <small>
          Later changes prevent undoing “{last[1]}”. Skipping removes only this undo entry.
        </small>
        <button
          className="button"
          type="button"
          disabled={busy || disabled}
          onClick={async () => {
            setBusy(true);
            try {
              await skipPeopleUndo(last[0]);
              setLast(null);
              setStale(undefined);
              changed();
            } catch (err) {
              notifyError(err, 'Could not skip this edit');
            } finally {
              setBusy(false);
              setRetry((n) => n + 1);
            }
          }}
        >
          Skip stale edit
        </button>
        <button
          className="button"
          type="button"
          disabled={busy}
          onClick={() => setStale(undefined)}
        >
          Cancel
        </button>
      </div>
    );
  }
  const undo = async () => {
    setBusy(true);
    try {
      await undoPeople(last[0]);
      setLast(null);
      changed();
      onUndo?.();
      notifySuccess('Restored previous People edit');
    } catch (err) {
      if (
        err instanceof ApiClientError &&
        (err.details as { stale_entry?: number } | null)?.stale_entry === last[0]
      )
        setStale(last[0]);
      else {
        setRetry((n) => n + 1);
        notifyError(err, 'Could not undo edit');
      }
    } finally {
      setBusy(false);
    }
  };
  return (
    <button
      type="button"
      className="button"
      disabled={disabled || busy}
      title="Undo the most recent People edit on this server"
      onClick={() => void undo()}
    >
      {busy ? 'Restoring…' : `Undo · ${last[1]}`}
    </button>
  );
}

function MoveFace({ faces, save }: { faces: DetectedFace[]; save: (id: string) => void }) {
  const [query, setQuery] = useState('');
  const [limit, setLimit] = useState(12);
  const [open, setOpen] = useState(false);
  const page = usePeoplePage(open, query);
  const key = personLookupKey(query);
  const assigned = new Set(faces.map((f) => f.person_id));
  const matches = (page.people ?? []).filter(
    (p) => !assigned.has(p.id) && personLookupKey(p.name || 'Unnamed').includes(key),
  );
  return (
    <details className="move-face" onToggle={(e) => setOpen(e.currentTarget.open)}>
      <summary>Move to person</summary>
      <input
        type="search"
        className="text-input"
        aria-label="Find person"
        placeholder="Search by name"
        value={query}
        onChange={(e) => {
          setQuery(e.target.value);
          setLimit(12);
        }}
      />
      <div className="move-face-list">
        {matches.slice(0, limit).map((p) => (
          <button
            type="button"
            className="button button-quiet"
            key={p.id}
            onClick={() => save(p.id)}
          >
            {p.cover_face_id && (
              <img
                loading="lazy"
                decoding="async"
                src={faceThumbUrl(p.cover_face_id)}
                width={38}
                height={38}
                alt=""
              />
            )}
            <span>
              {p.name || 'Unnamed'} · {plural(p.face_count, 'face')}
            </span>
          </button>
        ))}
      </div>
      {page.failed ? (
        <button type="button" className="button" onClick={page.retry}>
          Could not load people · Retry
        </button>
      ) : !page.people ? (
        <small>Loading people…</small>
      ) : (
        !matches.length && !page.more && <small>No matching people available for this photo.</small>
      )}
      {(matches.length > limit || page.more) && (
        <button
          type="button"
          className="button"
          disabled={page.busy}
          onClick={() => {
            if (limit >= matches.length) page.loadMore();
            setLimit(limit + 24);
          }}
        >
          Show more
        </button>
      )}
    </details>
  );
}

// A small or turned face can still be real. Keep it available for review
// without giving a weak automatic detection the prominence of a known face.
function possibleFace(face: DetectedFace) {
  return !face.person_id && face.assigned_by !== 'manual' && face.low_quality === true;
}

function faceLocation(face: DetectedFace): string {
  const x = face.bbox_x + face.bbox_w / 2;
  const y = face.bbox_y + face.bbox_h / 2;
  if (!Number.isFinite(x) || !Number.isFinite(y)) return '';
  const horizontal = x < 1 / 3 ? 'left' : x > 2 / 3 ? 'right' : 'center';
  return (y < 1 / 3 ? 'top ' : y > 2 / 3 ? 'bottom ' : '') + horizontal;
}

export function FaceReview({ assetId, admin }: { assetId: string; admin: boolean }) {
  const [failed, setFailed] = useState(false);
  const [retry, setRetry] = useState(0);
  const [faces, setFaces] = useState<DetectedFace[]>([]);
  const [showPossible, setShowPossible] = useState(false);
  const [edit, setEdit] = useState<string>();
  const [busy, setBusy] = useState(false);
  const [name, setName] = useState('');
  const revision = useAppStore((s) => s.libraryRevision);
  useEffect(() => {
    const request = new AbortController();
    setFailed(false);
    void getFaces(assetId, request.signal)
      .then((rows) => {
        if (request.signal.aborted) return;
        if (!Array.isArray(rows)) throw new Error('Invalid face list');
        setFaces(rows);
      })
      .catch(() => {
        if (!request.signal.aborted) {
          setFaces([]);
          setFailed(true);
        }
      });
    return () => request.abort();
  }, [assetId, revision, retry]);
  const {
    people,
    failed: peopleError,
    retry: retryNames,
    more: moreNames,
    busy: loadingNames,
    loadMore: loadMoreNames,
  } = usePeoplePage(!!edit && !!name.trim(), name, true);
  const [edited, setEdited] = useState(false);
  if (failed && admin)
    return (
      <button className="button button-quiet" type="button" onClick={() => setRetry((n) => n + 1)}>
        Could not load faces · Retry
      </button>
    );
  if (!faces.length) return admin && edited ? <UndoPeople /> : null;
  const nameKey = personLookupKey(name);
  const sameName = nameKey ? (people ?? []).filter((p) => personLookupKey(p.name) === nameKey) : [];
  const hiddenMatch = sameName.some((p) => p.is_hidden);
  const save = async (
    f: DetectedFace,
    kind: 'cover' | 'name' | 'move' | 'remove' | 'ignore',
    id?: string,
  ) => {
    setBusy(true);
    try {
      if (kind === 'cover' && f.person_id) await updatePerson(f.person_id, { cover_face_id: f.id });
      else
        await reassignFace(
          f.person_id ?? 'unassigned',
          f.id,
          kind === 'move'
            ? { target_person_id: id }
            : kind === 'name'
              ? { new_person_name: name.trim() }
              : {},
          kind === 'ignore',
        );
      setEdit(undefined);
      setEdited(true);
      changed();
      notifySuccess('Face corrected');
    } catch (err) {
      if (staleAssignment(err)) {
        setEdit(undefined);
        setName('');
        changed();
      }
      notifyError(err, 'Could not update this face');
    } finally {
      setBusy(false);
    }
  };
  const possible = faces.filter(possibleFace);
  const shown = faces.filter((f) => !possibleFace(f));
  const renderFace = (f: DetectedFace) => {
    const label = f.person_name || (f.person_id ? 'Unnamed' : 'Unassigned');
    const location = faces.length > 1 ? faceLocation(f) : '';
    const summary = (
      <>
        <img
          src={faceThumbUrl(f.id)}
          width="42"
          height="42"
          alt=""
          loading="lazy"
          decoding="async"
        />
        <span>{label}</span>
        {admin && <small>Edit</small>}
      </>
    );
    return (
      <div key={f.id} className="stack">
        {admin ? (
          <button
            type="button"
            className="button button-quiet face-review-row"
            disabled={busy}
            aria-label={[label, location, 'Edit'].filter(Boolean).join(' · ')}
            aria-expanded={edit === f.id}
            onClick={() => {
              setName('');
              setEdit(edit === f.id ? undefined : f.id);
            }}
          >
            {summary}
          </button>
        ) : (
          <div className="row face-review-row">{summary}</div>
        )}
        {admin && edit === f.id && (
          <fieldset disabled={busy} className="stack">
            <MoveFace faces={faces} save={(id) => void save(f, 'move', id)} />
            {peopleError && (
              <button type="button" className="button" onClick={retryNames}>
                Could not check this name · Retry
              </button>
            )}
            <input
              className="text-input"
              placeholder="New person’s name"
              aria-label="New person’s name"
              value={name}
              onChange={(e) => setName(e.target.value)}
              maxLength={100}
            />
            {sameName.length > 0 && (
              <>
                <small role="status">
                  {hiddenMatch
                    ? 'A hidden profile has this name. To review it, open People and choose Show hidden people.'
                    : 'That name is already in People. Choose an existing person or create a separate profile.'}
                </small>
                {sameName
                  .filter((p) => !p.is_hidden)
                  .map((p) => {
                    const present = faces.some((face) => face.person_id === p.id);
                    return (
                      <button
                        key={p.id}
                        type="button"
                        disabled={present}
                        className="button"
                        onClick={() => void save(f, 'move', p.id)}
                      >
                        {p.cover_face_id && (
                          <img width={36} height={36} src={faceThumbUrl(p.cover_face_id)} alt="" />
                        )}
                        {present ? 'Already in this photo' : 'Move to'} {p.name} ·{' '}
                        {plural(p.face_count, 'face')}
                      </button>
                    );
                  })}
                {moreNames && (
                  <button
                    type="button"
                    className="button"
                    onClick={loadMoreNames}
                    disabled={loadingNames}
                  >
                    More people with this name
                  </button>
                )}
              </>
            )}
            <button
              type="button"
              className="button"
              disabled={!nameKey || !people}
              onClick={() => void save(f, 'name')}
            >
              {sameName.length ? 'Create a different person with this name' : 'Create new person'}
            </button>
            {f.person_id && (
              <>
                <button type="button" className="button" onClick={() => void save(f, 'cover')}>
                  Set as cover
                </button>
                <button type="button" className="button" onClick={() => void save(f, 'remove')}>
                  Not this person
                </button>
              </>
            )}
            <button type="button" className="button" onClick={() => void save(f, 'ignore')}>
              Not a face · Ignore
            </button>
          </fieldset>
        )}
      </div>
    );
  };
  return (
    <section className="stack face-review">
      <div className="workspace-label">People in this photo</div>
      {shown.map(renderFace)}
      {possible.length > 0 && (
        <>
          <button
            type="button"
            className="button face-review-toggle"
            aria-expanded={showPossible}
            disabled={busy}
            onClick={() => {
              if (showPossible && possible.some((f) => f.id === edit)) {
                setEdit(undefined);
                setName('');
              }
              setShowPossible(!showPossible);
            }}
          >
            {showPossible ? 'Hide' : 'Show'} {plural(possible.length, 'possible face')}
          </button>
          {showPossible && (
            <>
              <small className="workspace-label">
                These may be small, blurry or turned away. They won’t start a profile on their own.
              </small>
              {possible.map(renderFace)}
            </>
          )}
        </>
      )}
      {admin && <UndoPeople disabled={busy} />}
    </section>
  );
}

export function FaceSamples({
  person,
  decision,
  matchLabel,
}: {
  person: PersonSummary;
  decision?: 'Keep' | 'Merge';
  matchLabel?: string;
}) {
  const [open, setOpen] = useState(false);
  const [failed, setFailed] = useState(false);
  const [retry, setRetry] = useState(0);
  const [samples, setSamples] = useState<{ id: string; rows: string[] }>();
  const ids = samples?.id === person.id ? samples.rows : undefined;
  useEffect(() => {
    if (!open || ids) return;
    const request = new AbortController();
    setFailed(false);
    void getSampleFaces(person.id, request.signal)
      .then((rows) => {
        if (!request.signal.aborted) setSamples({ id: person.id, rows });
      })
      .catch(() => {
        if (!request.signal.aborted) setFailed(true);
      });
    return () => request.abort();
  }, [person.id, open, ids, retry]);
  return (
    <details onToggle={(e) => setOpen(e.currentTarget.open)}>
      <summary>
        {decision && (
          <>
            <strong>{decision}</strong>
            <span className="repair-cover" aria-hidden="true">
              <PersonAvatar person={person} size={64} />
            </span>
          </>
        )}
        {matchLabel ? (
          <span className="match-sample">
            <span aria-hidden="true">
              <PersonAvatar person={person} size={38} />
            </span>
            <span>
              <strong>{matchLabel}</strong>
              <span>
                {person.name || 'Unnamed'} · {plural(person.face_count, 'face')}
              </span>
            </span>
          </span>
        ) : decision ? (
          <>
            <span>{person.name || 'Unnamed'}</span>
            <span className="repair-count">{plural(person.face_count, 'face')}</span>
          </>
        ) : (
          <span>
            {person.name || 'Unnamed'} · {plural(person.face_count, 'face')}
          </span>
        )}
      </summary>
      {failed && (
        <button type="button" className="button" onClick={() => setRetry((n) => n + 1)}>
          Retry samples
        </button>
      )}
      {open && !failed && !ids && <small role="status">Loading samples…</small>}
      {open && ids?.length === 0 && <small>No sample photos available</small>}
      {open &&
        ids?.map((id) => (
          <img
            key={id}
            src={faceThumbUrl(id)}
            width="68"
            height="68"
            alt="Face sample"
            loading="lazy"
          />
        ))}
    </details>
  );
}

// Keep the initial profile lookup and thumbnail requests small even on a
// first repair after years of imports. Only displayed groups may be applied.
const REPAIR_GROUP_PAGE = 12;
interface RepairPreview {
  groups: [string, string[]][];
  remaining: [string, string[]][];
  profiles: Map<string, PersonSummary>;
}

export function RebuildPeople({
  items,
  onReview,
}: {
  items: PersonSummary[];
  onReview: () => void;
}) {
  const [repair, setRepair] = useState<RepairPreview>();
  const [busy, setBusy] = useState(false);
  const preview = useRef<AbortController | null>(null);
  useEffect(() => () => preview.current?.abort(), []);
  const plan = repair?.groups;
  const names = repair?.profiles;
  const remaining = repair?.remaining.length ?? 0;
  const reveal = useRef<string | null>(null);
  const summary = useRef<HTMLElement>(null);
  const selected = plan?.flatMap(([id, sources]) => [id, ...sources]) ?? [];
  const missing = selected.some((id) => !names?.has(id));
  const skipGroup = (target: string) => {
    const at = plan?.findIndex(([id]) => id === target) ?? -1;
    const neighbor = at >= 0 && (plan?.[at + 1] ?? plan?.[at - 1]);
    if (neighbor) reveal.current = neighbor[0];
    else summary.current?.focus({ preventScroll: true });
    setRepair(
      (current) =>
        current && { ...current, groups: current.groups.filter(([id]) => id !== target) },
    );
  };
  const run = async (more = false) => {
    if (busy || missing) return;
    setBusy(true);
    const pending = !more && plan?.length ? null : new AbortController();
    preview.current = pending;
    const trigger = document.activeElement;
    try {
      if (pending) {
        const previous = more ? repair : undefined;
        const next = previous?.remaining ?? (await previewPeople(pending.signal));
        const groups = next.slice(0, REPAIR_GROUP_PAGE);
        if (pending.signal.aborted) return;
        // Freeze only the profiles in this preview. A background refresh of
        // the People grid must never silently approve a newer revision.
        const wanted = new Set(groups.flatMap(([id, sources]) => [id, ...sources]));
        const profiles = new Map<string, PersonSummary>(previous?.profiles);
        for (const person of items) {
          if (wanted.delete(person.id)) profiles.set(person.id, person);
        }
        const ids = Array.from(wanted);
        for (let i = 0; i < ids.length; i += 100) {
          const page = await listPeople({
            ids: ids.slice(i, i + 100),
            signal: pending.signal,
          });
          if (pending.signal.aborted) return;
          for (const person of page.items) profiles.set(person.id, person);
        }
        // A disabled Preview button may blur to the body during the request.
        // Follow its results unless the user has moved focus elsewhere.
        if (trigger === document.activeElement || document.activeElement === document.body) {
          reveal.current = groups[0]?.[0] ?? null;
        }
        setRepair({
          groups: [...(previous?.groups ?? []), ...groups],
          remaining: next.slice(groups.length),
          profiles,
        });
      } else if (repair) {
        const n = await rebuildPeople(
          repair.groups,
          selected.map((id) => repair.profiles.get(id)!),
        );
        setRepair(undefined);
        changed();
        notifySuccess(`Merged ${n} duplicate ${n === 1 ? 'profile' : 'profiles'}`);
      }
    } catch (err) {
      if (!pending?.signal.aborted) {
        if (err instanceof ApiClientError && err.status === 409) {
          setRepair(undefined);
          changed();
        }
        notifyError(err, 'Could not repair groups');
      }
    } finally {
      preview.current = null;
      setBusy(false);
    }
  };
  return (
    <details
      className="rebuild-people"
      onToggle={(e) => {
        if (!e.currentTarget.open) preview.current?.abort();
      }}
    >
      <summary ref={summary}>Repair existing groups</summary>
      {plan?.length ? (
        <p>
          Select a portrait to compare photos. <strong>Skip</strong> leaves out the whole group.
          <strong> Different people</strong> also keeps that pair apart in future reviews and
          automatic merges.
        </p>
      ) : (
        <p>Compare saved faces without running a model. You can undo a repair in People.</p>
      )}
      {missing && (
        <p role="alert">Some people have changed. Refresh People before applying these merges.</p>
      )}
      {repair && !repair.groups.length && !remaining && (
        <>
          <p role="status">
            {repair.profiles.size
              ? 'No groups selected. Preview again to include skipped groups.'
              : 'No groups meet the repair threshold. Review can still show possible matches.'}
          </p>
          <button type="button" className="button" disabled={busy} onClick={onReview}>
            Review possible matches
          </button>
        </>
      )}
      {remaining > 0 && (
        <p role="status">
          Only groups shown here can be applied. {plural(remaining, 'more group', 'more groups')}{' '}
          available.
        </p>
      )}
      {plan?.map(([target, sources], i) => (
        <div
          className="row repair-group"
          key={target}
          role="group"
          aria-label={`Repair group ${i + 1}`}
          tabIndex={-1}
          ref={(node) => {
            if (!node || reveal.current !== target) return;
            reveal.current = null;
            node.focus({ preventScroll: true });
            node.scrollIntoView?.({ block: 'nearest' });
          }}
        >
          {[target, ...sources].map((id) => {
            const p = names?.get(id);
            return p ? (
              <div className="repair-person" key={id}>
                <FaceSamples person={p} decision={id === target ? 'Keep' : 'Merge'} />
                {id !== target && (
                  <button
                    type="button"
                    className="button"
                    disabled={busy}
                    onClick={async () => {
                      setBusy(true);
                      try {
                        const keep = names?.get(target);
                        if (!keep) throw new Error('Refresh the review to see both profiles.');
                        await dismissMergeSuggestion(target, id, {
                          [target]: keep.updated_at_ms,
                          [id]: p.updated_at_ms,
                        });
                        skipGroup(target);
                        notifySuccess('Kept these people apart. Undo is available in People.');
                        changed();
                      } catch (err) {
                        notifyError(err, 'Could not keep people apart');
                      } finally {
                        setBusy(false);
                      }
                    }}
                  >
                    Different people
                  </button>
                )}
              </div>
            ) : null;
          })}
          <button
            type="button"
            className="button"
            disabled={busy}
            onClick={() => skipGroup(target)}
          >
            Skip
          </button>
        </div>
      ))}
      {remaining > 0 && (
        <button
          type="button"
          className="button"
          disabled={busy || missing}
          onClick={() => void run(true)}
        >
          {busy
            ? 'Working…'
            : `Show ${plural(Math.min(remaining, REPAIR_GROUP_PAGE), 'more group', 'more groups')}`}
        </button>
      )}
      {(!!plan?.length || !remaining) && (
        <button
          type="button"
          disabled={busy || missing}
          className="button"
          onClick={() => void run()}
        >
          {busy
            ? 'Working…'
            : plan?.length
              ? `Apply ${plan.length} ${plan.length === 1 ? 'group' : 'groups'}`
              : plan
                ? 'Preview again'
                : 'Preview changes'}
        </button>
      )}
      {plan && (
        <button
          type="button"
          className="button"
          disabled={busy}
          onClick={() => setRepair(undefined)}
        >
          Cancel
        </button>
      )}
    </details>
  );
}

export function RepeatedAssignments() {
  const [open, setOpen] = useState(false);
  const [data, setData] = useState<AssignmentConflict[]>();
  const [error, setError] = useState(false);
  const [busy, setBusy] = useState(false);
  const [skip, setSkip] = useState(0);
  const offset = Math.floor(skip / 100) * 100;
  const [retry, setRetry] = useState(0);
  const revision = useAppStore((s) => s.libraryRevision);
  const openPhoto = useAppStore((s) => s.openLightbox);
  useEffect(() => {
    if (!open) return;
    const request = new AbortController();
    setData(undefined);
    setError(false);
    void getAssignmentConflicts(offset, request.signal)
      .then((res) => {
        if (request.signal.aborted) return;
        if (!Array.isArray(res)) throw new Error('Invalid assignment list');
        if (!res.length && offset > 0) {
          setSkip(offset - 1);
          return;
        }
        setData(res);
        setSkip((index) => Math.min(offset + Math.max(0, res.length - 1), index));
      })
      .catch(() => {
        if (!request.signal.aborted) setError(true);
      });
    return () => request.abort();
  }, [open, retry, revision, offset]);
  const row = data?.[skip - offset];
  const unassign = async (face: string) => {
    if (!row) return;
    setBusy(true);
    try {
      await reassignFace(row.person_id, face, {});
      changed();
      notifySuccess('Face unassigned. Undo is available in People.');
    } catch (err) {
      if (staleAssignment(err)) changed();
      notifyError(err, 'Could not unassign this face');
    } finally {
      setBusy(false);
    }
  };
  return (
    <details className="rebuild-people" onToggle={(e) => setOpen(e.currentTarget.open)}>
      <summary>Check repeated assignments in one photo</summary>
      {open &&
        (error ? (
          <button className="button" type="button" onClick={() => setRetry((n) => n + 1)}>
            Could not check assignments · Retry
          </button>
        ) : !data ? (
          <small>Checking assignments…</small>
        ) : !row ? (
          <p>No repeated assignments found.</p>
        ) : (
          <>
            <p>
              {row.name || 'One profile'} appears {row.face_ids.length} times in this photo.
              Reflections and collages can be correct. Unassign only a face that belongs to someone
              else.
            </p>
            <div className="row" style={{ gap: 12, flexWrap: 'wrap' }}>
              {row.face_ids.map((id, i) => (
                <div key={id} className="stack">
                  <img
                    width={96}
                    height={96}
                    src={faceThumbUrl(id)}
                    alt={`Assigned face ${i + 1}`}
                  />
                  <button
                    type="button"
                    className="button"
                    disabled={busy}
                    aria-label={`Unassign face ${i + 1}`}
                    onClick={() => void unassign(id)}
                  >
                    Unassign
                  </button>
                </div>
              ))}
            </div>
            <div className="row" style={{ gap: 8, flexWrap: 'wrap' }}>
              <button
                type="button"
                className="button"
                onClick={() => openPhoto(row.asset_id, [row.asset_id])}
              >
                Inspect photo
              </button>
              <button
                type="button"
                className="button"
                disabled={busy || skip === 0}
                onClick={() => setSkip(skip - 1)}
              >
                Previous
              </button>
              <span>
                {skip + 1} of {row.total}
              </span>
              <button
                type="button"
                className="button"
                disabled={busy || skip + 1 >= row.total}
                onClick={() => setSkip(skip + 1)}
              >
                Next
              </button>
            </div>
          </>
        ))}
    </details>
  );
}
