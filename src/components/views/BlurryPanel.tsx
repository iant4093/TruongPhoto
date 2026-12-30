import { notifyTrashed } from '../../lib/trashFeedback';
import React, { useCallback, useEffect, useRef, useState } from 'react';
import { Check, Focus, Trash2 } from 'lucide-react';
import { getBlurryPhotos, keepBlurryPhotos, mediaThumbUrl, trashAssets } from '../../lib/api';
import { formatDateTime, plural } from '../../lib/format';
import { confirmAction, notifyError, notifySuccess } from '../../store/feedback';
import { errorMessage, useAppStore } from '../../store/useAppStore';
import type { BlurryPhoto } from '../../types/api';
import { EmptyState } from '../ui';

/** "Possibly blurry" photos: low focus/detail scores, blurriest first. Nothing is removed unless chosen. */
export const BlurryPanel: React.FC = () => {
  const user = useAppStore((s) => s.user);
  const openLightbox = useAppStore((s) => s.openLightbox);
  const bumpLibraryRevision = useAppStore((s) => s.bumpLibraryRevision);
  const libraryRevision = useAppStore((s) => s.libraryRevision);
  const canMutate = user?.role === 'admin' || user?.role === 'contributor';
  const [items, setItems] = useState<BlurryPhoto[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [busy, setBusy] = useState(false);

  const load = useCallback(async () => {
    setError(null);
    try {
      const res = await getBlurryPhotos();
      setItems(Array.isArray(res?.items) ? res.items : []);
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  // Photos trashed or kept elsewhere drop out; the list isn't re-sorted or extended.
  const seenRevision = useRef(libraryRevision);
  useEffect(() => {
    if (seenRevision.current === libraryRevision) return;
    seenRevision.current = libraryRevision;
    let cancelled = false;
    getBlurryPhotos()
      .then((res) => {
        if (cancelled || !Array.isArray(res?.items)) return;
        const still = new Set(res.items.map((i) => i.asset.id));
        setItems((prev) => prev.filter((i) => still.has(i.asset.id)));
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [libraryRevision]);

  const ids = items.map((i) => i.asset.id);
  const chosen = ids.filter((id) => selected.has(id));
  const removeChosen = () => {
    setItems((prev) => prev.filter((i) => !selected.has(i.asset.id)));
    setSelected(new Set());
  };

  const toggle = (id: string) =>
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });

  const handleTrash = async () => {
    const confirmed = await confirmAction(
      `Move ${plural(chosen.length, 'photo')} to Trash?`,
      'Move to Trash',
      'You can restore them from Recently Deleted until they are permanently removed.',
    );
    if (!confirmed) return;
    setBusy(true);
    try {
      const res = await trashAssets(chosen);
      notifyTrashed(res, `Moved ${plural(res.trashed_count, 'photo')} to Trash`, load);
      if (res.incomplete || res.trashed_count !== chosen.length) await load();
      else removeChosen();
      bumpLibraryRevision();
    } catch (err) {
      notifyError(err, 'Could not move photos to Trash');
    } finally {
      setBusy(false);
    }
  };

  const handleKeep = async () => {
    setBusy(true);
    try {
      await keepBlurryPhotos(chosen);
      notifySuccess(`Keeping ${plural(chosen.length, 'photo')}; they won't be listed again`);
      removeChosen();
    } catch (err) {
      notifyError(err, 'Could not save your answer');
    } finally {
      setBusy(false);
    }
  };

  if (loading) {
    return (
      <div className="view-loading" role="status">
        Looking for blurry photos…
      </div>
    );
  }
  if (error) {
    return (
      <div className="error-banner" role="alert">
        {error}
      </div>
    );
  }
  if (items.length === 0) {
    return (
      <EmptyState icon={<Focus size={28} strokeWidth={1.3} />} title="No blurry photos found" />
    );
  }

  return (
    <div>
      <div className="view-subtitle" style={{ marginBottom: 12 }}>
        {plural(items.length, 'photo')} with very little sharp detail, blurriest first. Some may be
        intentional (night skies, fog, motion), so nothing is removed unless you choose.
      </div>
      {canMutate && (
        <div className="duplicate-group-actions" style={{ marginBottom: 12 }}>
          <button
            type="button"
            className="button"
            disabled={busy}
            onClick={() => setSelected(chosen.length === ids.length ? new Set() : new Set(ids))}
          >
            {chosen.length === ids.length ? 'Select none' : 'Select all'}
          </button>
          <button
            type="button"
            className="button button-danger-quiet"
            disabled={busy || chosen.length === 0}
            onClick={() => void handleTrash()}
          >
            <Trash2 size={13} />
            <span>
              {chosen.length > 0
                ? `Move ${plural(chosen.length, 'photo')} to Trash`
                : 'Move to Trash'}
            </span>
          </button>
          <button
            type="button"
            className="button"
            disabled={busy || chosen.length === 0}
            onClick={() => void handleKeep()}
          >
            {chosen.length > 0 ? `Keep ${chosen.length}` : 'Keep'}
          </button>
        </div>
      )}
      <div className="blurry-grid">
        {items.map(({ asset }) => {
          const isSelected = selected.has(asset.id);
          return (
            <div
              key={asset.id}
              className={`duplicate-item blurry-item${isSelected ? ' is-selected' : ''}`}
            >
              <button
                type="button"
                className="duplicate-item-thumb"
                aria-label={`Open ${asset.title || 'photo'}`}
                onClick={() => openLightbox(asset.id, ids)}
              >
                <img
                  src={mediaThumbUrl(asset.id, asset.thumb_v)}
                  alt=""
                  loading="lazy"
                  decoding="async"
                />
              </button>
              {canMutate && (
                <button
                  type="button"
                  className="duplicate-item-check"
                  role="checkbox"
                  aria-checked={isSelected}
                  aria-label={isSelected ? 'Unselect' : 'Select'}
                  onClick={() => toggle(asset.id)}
                >
                  {isSelected && <Check size={13} />}
                </button>
              )}
              <div className="duplicate-item-meta">
                <span>{formatDateTime(asset.capture_at_ms)}</span>
              </div>
            </div>
          );
        })}
      </div>
    </div>
  );
};
