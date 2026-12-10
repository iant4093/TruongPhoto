import React, { useCallback, useEffect, useRef, useState } from 'react';
import { ChevronLeft, ChevronRight, Download, Play, X } from 'lucide-react';
import {
  getPublicAlbum,
  publicOriginalUrl,
  publicPreviewUrl,
  publicThumbUrl,
} from '../../lib/api';
import { plural } from '../../lib/format';
import type { PublicAlbumResponse } from '../../types/api';

/** Token from a `/s/<token>` share-link path, or `null` for any other page. */
export function sharedAlbumTokenFromPath(pathname: string): string | null {
  const match = /^\/s\/([A-Za-z0-9_-]{43})\/?$/.exec(pathname);
  return match ? match[1] : null;
}

/** Read-only album page opened from a share link (no account, no access to anything else). */
export const PublicAlbumView: React.FC<{ token: string }> = ({ token }) => {
  const [album, setAlbum] = useState<PublicAlbumResponse | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [openIndex, setOpenIndex] = useState<number | null>(null);
  const [videoFailed, setVideoFailed] = useState<string | null>(null);

  useEffect(() => {
    getPublicAlbum(token)
      .then((res) => {
        setAlbum(res);
        document.title = res.title;
      })
      .catch(() => setError('This shared album link is no longer available.'));
  }, [token]);

  const count = album?.items.length ?? 0;
  const step = useCallback(
    (delta: number) =>
      setOpenIndex((i) => (i === null || count === 0 ? i : (i + delta + count) % count)),
    [count],
  );

  // Focus moves into the viewer when it opens and back to the photo's tile when it closes.
  const closeRef = useRef<HTMLButtonElement | null>(null);
  const lastOpenedRef = useRef<number | null>(null);
  const isOpen = openIndex !== null;
  useEffect(() => {
    if (isOpen) {
      closeRef.current?.focus();
    } else if (lastOpenedRef.current !== null) {
      const tiles = document.querySelectorAll<HTMLButtonElement>('.public-album-tile');
      tiles[lastOpenedRef.current]?.focus();
    }
  }, [isOpen]);
  useEffect(() => {
    if (openIndex !== null) lastOpenedRef.current = openIndex;
  }, [openIndex]);
  // Swipe left/right between photos on phones.
  const touchStartX = useRef<number | null>(null);

  useEffect(() => {
    if (openIndex === null) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setOpenIndex(null);
      else if (e.key === 'ArrowRight') step(1);
      else if (e.key === 'ArrowLeft') step(-1);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [openIndex, step]);

  if (error) {
    return (
      <main className="public-album">
        <h1>Album unavailable</h1>
        <div className="public-album-sub">{error}</div>
      </main>
    );
  }
  if (!album) {
    return (
      <main className="public-album">
        <div className="view-loading" role="status">
          Loading album…
        </div>
      </main>
    );
  }

  const open = openIndex !== null ? album.items[openIndex] : null;

  return (
    <main className="public-album">
      <h1>{album.title}</h1>
      <div className="public-album-sub">
        {[plural(album.items.length, 'photo'), album.description].filter(Boolean).join(' · ')}
      </div>
      <div className="public-album-grid">
        {album.items.map((item, i) => (
          <button
            key={item.id}
            type="button"
            className="public-album-tile"
            aria-label={`Open photo ${i + 1}`}
            onClick={() => setOpenIndex(i)}
          >
            <img src={publicThumbUrl(token, item.id)} alt="" loading="lazy" decoding="async" />
            {item.kind === 'video' && (
              <Play
                size={18}
                fill="currentColor"
                style={{ position: 'absolute', right: 8, bottom: 8, color: '#fff' }}
              />
            )}
          </button>
        ))}
      </div>

      {open && (
        <div
          className="public-album-viewer"
          role="dialog"
          aria-modal="true"
          aria-label="Photo"
          onClick={() => setOpenIndex(null)}
          onTouchStart={(e) => {
            // Dragging the video's seek bar or volume is not a swipe to the next photo.
            const onVideo = e.target instanceof Element && e.target.closest('video') !== null;
            touchStartX.current = e.touches.length === 1 && !onVideo ? e.touches[0].clientX : null;
          }}
          onTouchEnd={(e) => {
            const start = touchStartX.current;
            touchStartX.current = null;
            if (start === null || count < 2) return;
            const dx = e.changedTouches[0].clientX - start;
            if (Math.abs(dx) > 50) step(dx < 0 ? 1 : -1);
          }}
        >
          {open.kind === 'video' && videoFailed === open.id ? (
            <div
              className="public-album-sub"
              style={{ color: '#fff', textAlign: 'center', padding: 24 }}
              onClick={(e) => e.stopPropagation()}
            >
              This video can&apos;t play in this browser.
              {album.allow_download ? ' Use the download button to save it instead.' : ''}
            </div>
          ) : open.kind === 'video' ? (
            <video
              onError={() => setVideoFailed(open.id)}
              key={open.id}
              src={publicOriginalUrl(token, open.id)}
              poster={publicPreviewUrl(token, open.id)}
              controls
              autoPlay
              playsInline
              style={{ maxWidth: '100%', maxHeight: '100%' }}
              onClick={(e) => e.stopPropagation()}
            />
          ) : (
            <img
              src={publicPreviewUrl(token, open.id)}
              alt=""
              onClick={(e) => e.stopPropagation()}
            />
          )}
          {album.allow_download && (
            <a
              className="icon-button"
              style={{ top: 16, right: 60 }}
              href={publicOriginalUrl(token, open.id, true)}
              download
              aria-label="Download original"
              title="Download original"
              onClick={(e) => e.stopPropagation()}
            >
              <Download size={20} />
            </a>
          )}
          <button
            ref={closeRef}
            type="button"
            className="icon-button"
            style={{ top: 16, right: 16 }}
            aria-label="Close"
            onClick={() => setOpenIndex(null)}
          >
            <X size={22} />
          </button>
          {count > 1 && (
            <>
              <button
                type="button"
                className="icon-button"
                style={{ left: 12, top: '50%' }}
                aria-label="Previous photo"
                onClick={(e) => {
                  e.stopPropagation();
                  step(-1);
                }}
              >
                <ChevronLeft size={28} />
              </button>
              <button
                type="button"
                className="icon-button"
                style={{ right: 12, top: '50%' }}
                aria-label="Next photo"
                onClick={(e) => {
                  e.stopPropagation();
                  step(1);
                }}
              >
                <ChevronRight size={28} />
              </button>
            </>
          )}
        </div>
      )}
    </main>
  );
};
