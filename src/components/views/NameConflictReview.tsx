import { personLookupKey } from '../../lib/personNames';
import React, { useEffect, useId, useRef, useState } from 'react';
import { User } from 'lucide-react';
import { faceThumbUrl, listPeople, mergePeople } from '../../lib/api';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';
import { plural } from '../../lib/format';
import { notifySuccess } from '../../store/feedback';
import { useAppStore } from '../../store/useAppStore';
import type { PersonSummary } from '../../types/api';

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

type Decision = PersonSummary | 'separate' | 'cancel';
interface Review {
  source: PersonSummary;
  name: string;
  matches: PersonSummary[];
  more: boolean;
  answer: (choice: Decision) => void;
}

function NameConflictReview({ review }: { review: Review }) {
  const [target, setTarget] = useState<PersonSummary>();
  const title = useId();
  const dialog = useRef<HTMLDialogElement>(null);
  const cancel = useRef<HTMLButtonElement>(null);

  useEffect(() => {
    const node = dialog.current!;
    const previous = document.activeElement;
    const layer = pushEscapeLayer();
    if (typeof node.showModal === 'function') node.showModal();
    else node.open = true;
    cancel.current?.focus();
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== 'Escape' || !isTopEscapeLayer(layer)) return;
      event.preventDefault();
      event.stopImmediatePropagation();
      review.answer('cancel');
    };
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('keydown', onKey, true);
      popEscapeLayer(layer);
      node.close?.();
      if (previous instanceof HTMLElement && previous.isConnected) previous.focus();
    };
  }, [review]);

  return (
    <dialog
      ref={dialog}
      className="panel confirm-dialog person-name-review"
      aria-labelledby={title}
      onCancel={(event) => {
        event.preventDefault();
        review.answer('cancel');
      }}
    >
      <h3 id={title}>Who is {review.name}?</h3>
      <div className="person-name-source">
        <PersonAvatar person={review.source} size={56} />
        <span>
          Renaming <strong>{review.source.name || 'Unnamed'}</strong>
          <small>{plural(review.source.face_count, 'face')}</small>
        </span>
      </div>
      <p>
        Select an existing profile to merge into, or keep this person separate with the same name.
      </p>
      <div className="person-name-options" role="radiogroup" aria-label="Existing profiles">
        {review.matches.map((p) => (
          <label className="person-name-option" key={p.id}>
            <input
              type="radio"
              name={title}
              checked={target?.id === p.id}
              onChange={() => setTarget(p)}
            />
            <PersonAvatar person={p} size={50} />
            <span>
              <strong>{p.name}</strong>
              <small>
                {plural(p.face_count, 'face')}
                {p.is_pinned && ' · Pinned'}
                {p.is_hidden && ' · Hidden'}
              </small>
            </span>
          </label>
        ))}
      </div>
      {review.more && <p>More profiles share this name. Use Merge people to choose another.</p>}
      {target?.is_hidden && <p role="status">The combined profile will stay hidden.</p>}
      <div className="confirm-actions">
        <button
          ref={cancel}
          type="button"
          className="button"
          onClick={() => review.answer('cancel')}
        >
          Cancel
        </button>
        <button type="button" className="button" onClick={() => review.answer('separate')}>
          Keep separate
        </button>
        <button
          type="button"
          className="button button-primary"
          disabled={!target}
          onClick={() => target && review.answer(target)}
        >
          Merge into selected
        </button>
      </div>
    </dialog>
  );
}

/** A name alone never chooses a merge target. Closing the view also cancels
 * an unanswered question, including an outstanding name lookup. */
export function useNameReview(context: string | null) {
  const [review, setReview] = useState<Review>();
  const pending = useRef<AbortController | null>(null);
  useEffect(() => {
    setReview(undefined);
    return () => pending.current?.abort();
  }, [context]);

  async function reviewName(source: PersonSummary, name: string): Promise<Decision> {
    pending.current?.abort();
    const key = personLookupKey(name);
    if (!key || key === personLookupKey(source.name)) return 'separate';
    const request = new AbortController();
    pending.current = request;
    const { signal } = request;
    try {
      const page = await listPeople({
        section: 'exact',
        include_hidden: true,
        q: key,
        limit: 100,
        signal,
      });
      if (signal.aborted) return 'cancel';
      const matches = page.items.filter(
        (p) => p.id !== source.id && personLookupKey(p.name) === key,
      );
      if (!matches.length) return 'separate';
      const choice = await new Promise<Decision>((resolve) => {
        const cancel = () => resolve('cancel');
        signal.addEventListener('abort', cancel, { once: true });
        setReview({
          source,
          name: name.trim(),
          matches,
          more: !!page.next_cursor,
          answer: (decision) => {
            signal.removeEventListener('abort', cancel);
            setReview(undefined);
            resolve(decision);
          },
        });
      });
      if (signal.aborted || choice === 'cancel') return 'cancel';
      if (choice === 'separate') return choice;
      const res = await mergePeople({
        source_person_ids: [source.id],
        target_person_id: choice.id,
        expected_versions: {
          [source.id]: source.updated_at_ms,
          [choice.id]: choice.updated_at_ms,
        },
      });
      if (res.merged_ids && !res.merged_ids.includes(source.id))
        throw new Error('This profile changed. Refresh People and try again.');
      notifySuccess(
        `Merged ${plural(res.merged_faces, 'face')} into ${res.person.name || 'Unnamed'}`,
      );
      useAppStore.getState().bumpLibraryRevision();
      return res.person;
    } catch (err) {
      if (signal.aborted) return 'cancel';
      throw err;
    } finally {
      if (pending.current === request) pending.current = null;
    }
  }

  return { reviewName, nameDialog: review && <NameConflictReview review={review} /> };
}
