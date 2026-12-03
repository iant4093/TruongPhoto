import React, { useCallback, useEffect, useState } from 'react';
import { GitMerge, Users } from 'lucide-react';
import {
  dismissMergeSuggestion,
  getMergeSuggestions,
  mergeObviousPeople,
  mergePeople,
} from '../../lib/api';
import { plural } from '../../lib/format';
import { notifyError, notifySuccess } from '../../store/feedback';
import { useAppStore } from '../../store/useAppStore';
import type { PersonMergeSuggestion } from '../../types/api';
import { EmptyState } from '../ui';
import { PersonAvatar } from './PeopleView';

/** Matches at least this similar are merged by "Merge obvious" (same rule as the server). */
const OBVIOUS_MATCH_SIMILARITY = 0.75;

const suggestionKey = (s: PersonMergeSuggestion) => `${s.keep.id}:${s.merge.id}`;

/** "Same person?": pairs of people whose faces look alike, answered with Merge or Not the same. */
export const MergeSuggestionsPanel: React.FC = () => {
  const libraryRevision = useAppStore((s) => s.libraryRevision);
  const bumpLibraryRevision = useAppStore((s) => s.bumpLibraryRevision);
  const [items, setItems] = useState<PersonMergeSuggestion[]>([]);
  const [loading, setLoading] = useState(true);
  const [busyKey, setBusyKey] = useState<string | null>(null);
  const [mergingObvious, setMergingObvious] = useState(false);

  const load = useCallback(async () => {
    try {
      const res = await getMergeSuggestions();
      const list = Array.isArray(res?.items) ? res.items : [];
      setItems(list.filter((s) => s?.keep?.id && s?.merge?.id));
    } catch {
      setItems([]);
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load, libraryRevision]);

  const accept = async (s: PersonMergeSuggestion) => {
    setBusyKey(suggestionKey(s));
    try {
      const res = await mergePeople({ source_person_ids: [s.merge.id], target_person_id: s.keep.id });
      notifySuccess(`Merged ${plural(res.merged_faces, 'face')} into ${res.person.name || 'Unnamed'}`);
      setItems((prev) => prev.filter((x) => x.keep.id !== s.merge.id && x.merge.id !== s.merge.id));
      bumpLibraryRevision();
    } catch (err) {
      notifyError(err, 'Could not merge people');
    } finally {
      setBusyKey(null);
    }
  };

  const reject = async (s: PersonMergeSuggestion) => {
    setBusyKey(suggestionKey(s));
    try {
      await dismissMergeSuggestion(s.keep.id, s.merge.id);
      setItems((prev) => prev.filter((x) => suggestionKey(x) !== suggestionKey(s)));
    } catch (err) {
      notifyError(err, 'Could not save your answer');
    } finally {
      setBusyKey(null);
    }
  };

  const obviousCount = items.filter((s) => s.similarity >= OBVIOUS_MATCH_SIMILARITY).length;
  const mergeObvious = async () => {
    setMergingObvious(true);
    try {
      const res = await mergeObviousPeople();
      notifySuccess(`Merged ${plural(res.people_merged, 'duplicate person', 'duplicate people')}`);
      bumpLibraryRevision();
      await load();
    } catch (err) {
      notifyError(err, 'Could not merge people');
    } finally {
      setMergingObvious(false);
    }
  };

  if (loading) {
    return (
      <div className="view-loading" role="status">
        Looking for people who appear twice…
      </div>
    );
  }
  if (items.length === 0) {
    return (
      <EmptyState
        icon={<Users size={28} strokeWidth={1.3} />}
        title="No look-alike people"
        description="When the same person shows up as two groups on the People page, they appear here."
      />
    );
  }

  return (
    <section className="merge-suggestions" aria-label="Suggested merges">
      <div className="merge-suggestions-head">
        <div>
          <strong>Same person?</strong>
          <span className="merge-suggestions-sub">
            {plural(items.length, 'pair')} of people look alike. Merging combines their photos;
            nothing is deleted.
          </span>
        </div>
        {obviousCount > 0 && (
          <button
            type="button"
            className="button button-primary"
            disabled={mergingObvious}
            title="Merge the pairs whose faces are near-identical"
            onClick={() => void mergeObvious()}
          >
            <GitMerge size={13} />
            <span>{mergingObvious ? 'Merging…' : `Merge ${obviousCount} obvious`}</span>
          </button>
        )}
      </div>
      <div className="merge-suggestions-list">
        {items.map((s) => {
          const key = suggestionKey(s);
          const busy = busyKey === key;
          return (
            <div key={key} className="merge-suggestion-card">
              <div className="merge-suggestion-faces">
                {[s.keep, s.merge].map((p) => (
                  <div key={p.id} className="merge-suggestion-person">
                    <PersonAvatar person={p} size={56} />
                    <span className="merge-suggestion-name">{p.name || 'Unnamed'}</span>
                    <span className="merge-suggestion-count">{plural(p.face_count, 'face')}</span>
                  </div>
                ))}
              </div>
              <div className="merge-suggestion-actions">
                <button
                  type="button"
                  className="button button-primary"
                  disabled={busy}
                  onClick={() => void accept(s)}
                >
                  <GitMerge size={13} />
                  <span>Merge</span>
                </button>
                <button
                  type="button"
                  className="button"
                  disabled={busy}
                  onClick={() => void reject(s)}
                >
                  Not the same
                </button>
              </div>
            </div>
          );
        })}
      </div>
    </section>
  );
};
