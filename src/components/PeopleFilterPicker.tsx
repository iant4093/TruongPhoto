import { useEffect, useId, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { Check, CircleMinus, X } from 'lucide-react';
import { listPeople } from '../lib/api';
import { plural } from '../lib/format';
import type { PersonSummary, SearchRequest } from '../types/api';
import { PersonAvatar } from './PersonAvatar';
import { SegmentedControl } from './ui';
import { PEOPLE_PAGE_SIZE, usePeoplePage } from './usePeoplePage';
import { usePickerDialog } from './usePickerDialog';

const LIMIT = 50;
type Choice = 'include' | 'exclude';
type Props = {
  initial: SearchRequest;
  onClose: () => void;
  onApply: (patch: Partial<SearchRequest>, single?: PersonSummary) => void;
};

function initialSelection(initial: SearchRequest) {
  const choices = new Map<string, Choice>();
  for (const id of initial.person_ids ?? []) choices.set(id, 'include');
  for (const id of initial.exclude_person_ids ?? []) choices.set(id, 'exclude');
  return choices;
}

export function PeopleFilterPicker({ initial, onClose, onApply }: Props) {
  const { dialog, close } = usePickerDialog(onClose);
  const title = useId();
  const [query, setQuery] = useState('');
  const [review, setReview] = useState(false);
  const [any, setAny] = useState(!!initial.match_any_person);
  const [choices, setChoices] = useState(() => initialSelection(initial));
  const [remembered, setRemembered] = useState(() => new Map<string, PersonSummary>());
  const [unavailable, setUnavailable] = useState(() => new Set<string>());
  const picker = usePeoplePage(true, query);
  const [desiredPage, setPage] = useState(0);
  const profiles = useMemo(() => new Map(picker.people?.map((p) => [p.id, p])), [picker.people]);
  const lastPage = Math.max(0, Math.ceil(profiles.size / PEOPLE_PAGE_SIZE) - 1);
  const page = Math.min(lastPage, desiredPage);
  const canAdvance = page < lastPage || picker.more;
  const selected = [...choices.keys()];
  const included = selected.filter((id) => choices.get(id) === 'include');
  const excluded = selected.filter((id) => choices.get(id) === 'exclude');
  const profile = (id: string) => profiles.get(id) ?? remembered.get(id);
  const chosenButton = useRef<HTMLButtonElement>(null);
  const field = useRef<HTMLInputElement>(null);
  const lookup = review ? selected.filter((id) => !profile(id) && !unavailable.has(id)) : [];
  const lookupKey = JSON.stringify(lookup);

  // Saved searches may reference people outside the loaded pages. Look up
  // just those selections in one scoped request, only when reviewing them.
  useEffect(() => {
    const ids = JSON.parse(lookupKey) as string[];
    if (!ids.length) return;
    const controller = new AbortController();
    void listPeople({ ids, signal: controller.signal }).then(
      ({ items }) => {
        if (controller.signal.aborted) return;
        const missing = new Set(ids);
        const found = items.filter((p) => !p.is_hidden && missing.delete(p.id));
        setRemembered((prev) => {
          const next = new Map(prev);
          for (const p of found) next.set(p.id, p);
          return next;
        });
        setUnavailable((prev) => new Set([...prev, ...missing]));
      },
      () => {
        if (!controller.signal.aborted) setUnavailable((prev) => new Set([...prev, ...ids]));
      },
    );
    return () => controller.abort();
  }, [lookupKey]);

  const choose = (id: string, kind: Choice) => {
    const next = new Map(choices);
    if (next.get(id) === kind) {
      next.delete(id);
      if (review) chosenButton.current?.focus({ preventScroll: true });
    } else {
      next.set(id, kind);
    }
    const person = profile(id);
    setRemembered((prev) => {
      const cache = new Map(prev);
      if (!next.has(id)) cache.delete(id);
      else if (person) cache.set(id, person);
      return cache;
    });
    setChoices(next);
  };
  const apply = () => {
    onApply(
      {
        person_ids: included.length ? included : null,
        exclude_person_ids: excluded.length ? excluded : null,
        match_any_person: included.length > 1 && any,
        ...(included.length && initial.has_people === false ? { has_people: null } : {}),
      },
      included.length === 1 ? profile(included[0]) : undefined,
    );
  };
  const start = page * PEOPLE_PAGE_SIZE;
  const ids = review
    ? selected
    : (picker.people?.slice(start, start + PEOPLE_PAGE_SIZE).map((person) => person.id) ?? []);
  const paged = !review && (lastPage > 0 || picker.more);
  const shortList = review
    ? selected.length < 5
    : !query.trim() && !!picker.people && !paged && profiles.size < 5;

  return createPortal(
    <dialog
      ref={dialog}
      className="panel confirm-dialog people-filter-picker"
      aria-labelledby={title}
      onCancel={(e) => {
        e.preventDefault();
        onClose();
      }}
      onClick={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div className={`people-filter-body${shortList ? ' is-short' : ''}`}>
        <header className="album-picker-header">
          <h3 id={title}>Filter by people</h3>
          <button
            ref={close}
            type="button"
            className="button"
            aria-label="Close people picker"
            onClick={onClose}
          >
            <X size={18} />
          </button>
        </header>
        <div className="people-filter-search">
          <input
            ref={field}
            type="search"
            className="text-input"
            aria-label="Find a person"
            placeholder="Find a person"
            value={review ? '' : query}
            onChange={(e) => {
              setReview(false);
              setPage(0);
              setQuery(e.currentTarget.value);
            }}
            onKeyDown={(e) => {
              if (e.key === 'Enter') e.preventDefault();
            }}
          />
          <button
            ref={chosenButton}
            type="button"
            className="button"
            aria-pressed={review}
            onClick={() => {
              setReview(!review);
              setUnavailable(new Set());
            }}
          >
            {review ? 'All people' : `Selected (${selected.length})`}
          </button>
        </div>
        {included.length < 2 && (
          <span className="people-filter-hint">Select a portrait to include that person.</span>
        )}
        {included.length > 1 && (
          <SegmentedControl
            value={any ? 'any' : 'all'}
            options={[
              ['all', 'Match all'],
              ['any', 'Match any'],
            ]}
            onChange={(mode) => setAny(mode === 'any')}
          />
        )}
        <div
          className="people-filter-list"
          key={review ? 'selected' : `page-${page}-${query.trim()}`}
          role="group"
          aria-label={review ? 'Selected people' : 'Available people'}
        >
          {!review && !picker.people && !picker.failed && (
            <span role="status">Loading people…</span>
          )}
          {review && selected.some((id) => unavailable.has(id) && !profile(id)) && (
            <button
              type="button"
              className="button"
              onClick={() => {
                chosenButton.current?.focus({ preventScroll: true });
                setUnavailable(new Set());
              }}
            >
              Retry unavailable profiles
            </button>
          )}
          {ids.map((id, index) => {
            const person = profile(id);
            const mode = choices.get(id);
            const name = person?.name?.trim() || 'Unnamed';
            const label = person
              ? `${name}, ${plural(person.face_count, 'face')}`
              : `Profile ${index + 1}`;
            if (!person)
              return (
                <div key={id} className="people-filter-row">
                  <span>{unavailable.has(id) ? 'Profile unavailable' : 'Loading…'}</span>
                  {mode && (
                    <button
                      type="button"
                      className="button"
                      aria-label={`Remove ${label}`}
                      onClick={() => choose(id, mode)}
                    >
                      Remove
                    </button>
                  )}
                </div>
              );
            return (
              <div key={id} className="people-filter-row" data-choice={mode}>
                <button
                  type="button"
                  aria-label={`Include ${label}`}
                  aria-pressed={mode === 'include'}
                  className="people-filter-include"
                  disabled={mode !== 'include' && included.length >= LIMIT}
                  onClick={() => choose(id, 'include')}
                >
                  <PersonAvatar person={person} size={38} />
                  <span className="people-filter-name">
                    <strong>{name}</strong>
                    <small>{plural(person.face_count, 'face')}</small>
                  </span>
                  {mode === 'include' && <Check size={18} aria-hidden="true" />}
                </button>
                <button
                  type="button"
                  aria-label={`Exclude ${label}`}
                  aria-pressed={mode === 'exclude'}
                  className="people-filter-exclude"
                  disabled={mode !== 'exclude' && excluded.length >= LIMIT}
                  onClick={() => choose(id, 'exclude')}
                >
                  <CircleMinus size={15} aria-hidden="true" />
                  {mode === 'exclude' ? 'Excluded' : 'Exclude'}
                </button>
              </div>
            );
          })}
          {review && !ids.length && (
            <button
              type="button"
              className="button"
              onClick={() => {
                setReview(false);
                field.current?.focus();
              }}
            >
              See all people
            </button>
          )}
          {!review && picker.people && !ids.length && !picker.failed && (
            <span role="status">{query.trim() ? 'No matching people.' : 'No people found.'}</span>
          )}
          {!review && picker.failed && !paged && (
            <button type="button" className="button" onClick={picker.retry}>
              Retry people
            </button>
          )}
        </div>
        {paged && (
          <div className="people-filter-pages">
            <button
              type="button"
              className="button"
              aria-disabled={!page || picker.busy}
              onClick={() => {
                if (page && !picker.busy) setPage(page - 1);
              }}
            >
              Previous
            </button>
            <span role="status">Page {page + 1}</span>
            <button
              type="button"
              className="button"
              aria-disabled={!canAdvance || picker.busy}
              onClick={() => {
                if (picker.busy || !canAdvance) return;
                setPage(page + 1);
                if (page === lastPage) picker.loadMore();
              }}
            >
              {picker.busy
                ? 'Loading…'
                : picker.failed && page === lastPage
                  ? 'Retry people'
                  : 'More people'}
            </button>
          </div>
        )}
        {(included.length >= LIMIT || excluded.length >= LIMIT) && (
          <span role="status">Up to {LIMIT} people per group.</span>
        )}
        <footer>
          <button
            type="button"
            className="button"
            disabled={!selected.length}
            onClick={() => {
              setChoices(new Map());
              setRemembered(new Map());
              setAny(false);
              setReview(false);
              field.current?.focus();
            }}
          >
            Clear
          </button>
          <button type="button" className="button" onClick={onClose}>
            Cancel
          </button>
          <button type="button" className="button button-primary" onClick={apply}>
            Apply
          </button>
        </footer>
      </div>
    </dialog>,
    document.body,
  );
}
