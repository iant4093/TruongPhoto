import { useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { X } from 'lucide-react';
import { listAlbums } from '../lib/api';
import { cycleDialogTab } from '../lib/dialogFocus';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../lib/escapeStack';
import { plural } from '../lib/format';
import { errorMessage } from '../store/useAppStore';
import type { AlbumSummary } from '../types/api';

const PAGE_SIZE = 50;

export function AlbumPicker({
  onClose,
  onChoose,
}: {
  onClose: () => void;
  onChoose: (album: AlbumSummary) => void;
}) {
  const title = useId();
  const dialog = useRef<HTMLDialogElement>(null);
  const close = useRef<HTMLButtonElement>(null);
  const [albums, setAlbums] = useState<AlbumSummary[]>();
  const [error, setError] = useState<string>();
  const [attempt, setAttempt] = useState(0);
  const [search, setSearch] = useState('');
  const [limit, setLimit] = useState(PAGE_SIZE);

  useLayoutEffect(() => {
    const node = dialog.current!;
    const previous = document.activeElement;
    const layer = pushEscapeLayer();
    if (typeof node.showModal === 'function') node.showModal();
    else node.open = true;
    close.current?.focus({ preventScroll: true });
    const onKey = (event: KeyboardEvent) => {
      if (!isTopEscapeLayer(layer) || event.isComposing) return;
      cycleDialogTab(event, node);
      if (event.key !== 'Escape') return;
      event.preventDefault();
      event.stopImmediatePropagation();
      onClose();
    };
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('keydown', onKey, true);
      popEscapeLayer(layer);
      node.close?.();
      if (previous instanceof HTMLElement && previous.isConnected)
        previous.focus({ preventScroll: true });
    };
  }, [onClose]);

  useEffect(() => {
    const controller = new AbortController();
    const { signal } = controller;
    void listAlbums(signal, true).then(
      ({ items }) => {
        if (!signal.aborted) setAlbums(items);
      },
      (err) => {
        if (!signal.aborted) setError(errorMessage(err) || 'Could not load albums.');
      },
    );
    return () => controller.abort();
  }, [attempt]);

  const matches = useMemo(() => {
    const query = search.trim().toLowerCase();
    return query ? albums?.filter((album) => album.title.toLowerCase().includes(query)) : albums;
  }, [albums, search]);

  return (
    <dialog
      ref={dialog}
      className="panel confirm-dialog album-picker"
      aria-labelledby={title}
      onCancel={(event) => {
        event.preventDefault();
        onClose();
      }}
      onClick={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <div className="album-picker-body">
        <div className="album-picker-header">
          <h3 id={title}>Choose album</h3>
          <button
            ref={close}
            type="button"
            className="button button-quiet"
            aria-label="Close album picker"
            onClick={onClose}
          >
            <X size={18} />
          </button>
        </div>
        {error ? (
          <>
            <div role="alert" className="view-subtitle">
              {error}
            </div>
            <button
              type="button"
              className="button"
              onClick={() => {
                setError(undefined);
                setAttempt((n) => n + 1);
                close.current?.focus();
              }}
            >
              Retry
            </button>
          </>
        ) : !albums ? (
          <div role="status" className="view-subtitle">
            Loading albums…
          </div>
        ) : albums.length === 0 ? (
          <div role="status" className="view-subtitle">
            No albums available. Create one in Albums or ask an owner for permission to add photos.
          </div>
        ) : (
          <>
            <input
              type="search"
              className="text-input"
              placeholder="Find an album"
              aria-label="Find an album"
              value={search}
              onChange={(event) => {
                setSearch(event.target.value);
                setLimit(PAGE_SIZE);
              }}
            />
            {matches?.length ? (
              <div className="album-picker-options" key={search}>
                {matches.slice(0, limit).map((album) => (
                  <button
                    type="button"
                    className="button album-picker-option"
                    key={album.id}
                    onClick={() => onChoose(album)}
                  >
                    <span>{album.title}</span>
                    <small>{plural(album.asset_count, 'item')}</small>
                  </button>
                ))}
                {matches.length > limit && (
                  <button
                    type="button"
                    className="button"
                    onClick={() => setLimit((count) => count + PAGE_SIZE)}
                  >
                    Show more albums
                  </button>
                )}
              </div>
            ) : (
              <div role="status" className="view-subtitle">
                No albums match your search.
              </div>
            )}
          </>
        )}
      </div>
    </dialog>
  );
}
