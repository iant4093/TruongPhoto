import React, { useEffect, useState } from 'react';
import { Search, Sparkles, X } from 'lucide-react';
import { createSmartAlbum, deleteSmartAlbum, listSmartAlbums } from '../lib/api';
import { confirmAction, notifyError, notifySuccess } from '../store/feedback';
import { useAppStore } from '../store/useAppStore';
import type { SmartAlbumView } from '../types/api';

/** "Save as smart album" for the current search (shown in the search results header). */
export const SaveSmartAlbumButton: React.FC = () => {
  const searchRequest = useAppStore((s) => s.searchRequest);
  const searchQuery = useAppStore((s) => s.searchQuery);
  const [open, setOpen] = useState(false);
  const [title, setTitle] = useState('');
  const [saving, setSaving] = useState(false);

  if (!searchQuery.trim()) return null;

  const save = async (e: React.FormEvent) => {
    e.preventDefault();
    const name = title.trim() || searchQuery.trim();
    setSaving(true);
    try {
      await createSmartAlbum(name, { ...searchRequest, query: searchQuery.trim(), offset: 0 });
      notifySuccess(`Saved "${name}" as a smart album`);
      setOpen(false);
    } catch (err) {
      notifyError(err, 'Could not save the smart album');
    } finally {
      setSaving(false);
    }
  };

  return open ? (
    <form className="row" style={{ gap: 6 }} onSubmit={(e) => void save(e)}>
      <input
        className="text-input"
        aria-label="Smart album name"
        placeholder={searchQuery.trim()}
        value={title}
        autoFocus
        onChange={(e) => setTitle(e.target.value)}
        style={{ width: 180 }}
      />
      <button type="submit" className="button button-primary" disabled={saving}>
        Save
      </button>
      <button type="button" className="button" onClick={() => setOpen(false)}>
        Cancel
      </button>
    </form>
  ) : (
    <button
      type="button"
      className="button"
      title="Keep this search as an album that fills itself as new photos arrive"
      onClick={() => {
        setTitle(searchQuery.trim());
        setOpen(true);
      }}
    >
      <Sparkles size={13} />
      <span>Save as smart album</span>
    </button>
  );
};

/** The last list shown and whose it was, so coming back from an album draws it at once (Back
 * keeps its place). */
let lastSmartAlbums: { userId: string | null; items: SmartAlbumView[] } = {
  userId: null,
  items: [],
};

/** The user's smart albums (saved searches) on the Albums page. */
export const SmartAlbumsSection: React.FC = () => {
  const runSearch = useAppStore((s) => s.runSearch);
  const userId = useAppStore((s) => s.user?.id ?? null);
  const [items, setItems] = useState<SmartAlbumView[]>(() =>
    lastSmartAlbums.userId === userId ? lastSmartAlbums.items : [],
  );
  useEffect(() => {
    lastSmartAlbums = { userId, items };
  }, [userId, items]);

  useEffect(() => {
    let cancelled = false;
    listSmartAlbums()
      .then((res) => {
        if (!cancelled) setItems(Array.isArray(res?.items) ? res.items : []);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, []);

  if (items.length === 0) return null;

  const remove = async (album: SmartAlbumView) => {
    const ok = await confirmAction(
      `Delete smart album "${album.title}"?`,
      'Delete',
      'Only the saved search is removed; no photos are affected.',
    );
    if (!ok) return;
    try {
      await deleteSmartAlbum(album.id);
      setItems((prev) => prev.filter((a) => a.id !== album.id));
    } catch (err) {
      notifyError(err, 'Could not delete the smart album');
    }
  };

  return (
    <section className="memories-section" aria-label="Smart albums">
      <div className="memories-section-head">
        <h2>Smart albums</h2>
      </div>
      <div className="smart-album-list">
        {items.map((album) => (
          <div key={album.id} className="smart-album-chip">
            <button
              type="button"
              className="smart-album-open"
              onClick={() => void runSearch({ ...album.request, offset: 0 }).catch(() => {})}
            >
              <Search size={13} />
              <span>{album.title}</span>
            </button>
            <button
              type="button"
              className="icon-button"
              aria-label={`Delete smart album ${album.title}`}
              onClick={() => void remove(album)}
            >
              <X size={13} />
            </button>
          </div>
        ))}
      </div>
    </section>
  );
};
