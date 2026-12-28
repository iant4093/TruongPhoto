import { observeVisibility, pageHidden as isPageHidden } from '../lib/pageVisibility';
import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { ChevronLeft, ChevronRight, Pause, Play, X } from 'lucide-react';
import { create } from 'zustand';
import { mediaPreviewUrl } from '../lib/api';
import { cycleDialogTab, focusDialog } from '../lib/dialogFocus';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../lib/escapeStack';
import { sizedPreviewUrl } from './lightbox/lightboxCache';

/** Seconds each photo stays on screen. */
const SLIDE_SECONDS = 4;

interface SlideshowState {
  run: number;
  ids: string[];
  title: string;
  start: (ids: string[], title: string) => void;
  stop: () => void;
}

/** Global slideshow controller: any view can start a slideshow of a list of photos. */
export const useSlideshow = create<SlideshowState>((set) => ({
  run: 0,
  ids: [],
  title: '',
  start: (ids, title) => set((s) => ({ run: s.run + 1, ids: ids.filter(Boolean), title })),
  stop: () => set({ ids: [], title: '' }),
}));

/** Starts a slideshow (oldest first, as memories are usually told). */
export function playSlideshow(ids: string[], title: string): void {
  if (ids.length === 0) return;
  useSlideshow.getState().start(ids, title);
}

const LOAD_TIMEOUT = 15_000;
const preview = (id: string) => sizedPreviewUrl(mediaPreviewUrl(id));

/** Full-screen slideshow with crossfades, mounted only during playback. */
export const SlideshowHost: React.FC = () => {
  const show = useSlideshow();
  return show.ids.length ? <Player key={show.run} {...show} /> : null;
};

function Player({ ids, title, stop }: SlideshowState) {
  const [index, setIndex] = useState(0);
  const [playing, setPlaying] = useState(true);
  const [shown, setShown] = useState<string | null>(null);
  const [previous, setPrevious] = useState<string | null>(null);
  const [failed, setFailed] = useState<string | null>(null);
  const [hidden, setHidden] = useState(isPageHidden);
  const misses = useRef(0);
  const rootRef = useRef<HTMLDivElement | null>(null);
  const count = ids.length;
  // A viewport resize must not restart a failed or in-flight preview.
  const current = useMemo(() => preview(ids[index] ?? ids[0]), [ids, index]);
  const ready = current === shown;
  const unavailable = current === failed;
  const step = useCallback(
    (delta: number) => {
      setFailed(null);
      setIndex((i) => (i + delta + count) % count);
    },
    [count],
  );
  const close = useCallback(() => {
    if (rootRef.current && document.fullscreenElement === rootRef.current) {
      document.exitFullscreen?.().catch(() => {});
    }
    stop();
  }, [stop]);

  useEffect(() => {
    const root = rootRef.current;
    const restoreFocus = focusDialog(root);
    const layer = pushEscapeLayer();
    let owned = false;
    const onChange = () => {
      if (owned && document.fullscreenElement !== root) stop();
      owned = document.fullscreenElement === root;
    };
    document.addEventListener('fullscreenchange', onChange);
    if (!document.fullscreenElement) root?.requestFullscreen?.().catch(() => {});
    const visibility = () => setHidden(isPageHidden());
    visibility();
    const unwatch = observeVisibility(visibility);
    const onKey = (event: KeyboardEvent) => {
      if (!isTopEscapeLayer(layer) || event.altKey || event.ctrlKey || event.metaKey) return;
      if (event.key === 'Tab') {
        cycleDialogTab(event, root);
        return;
      }
      if (event.key === 'Escape') close();
      else if (count < 2) return;
      else if (event.key === 'ArrowRight') step(1);
      else if (event.key === 'ArrowLeft') step(-1);
      else if (event.key === ' ') {
        // Keep the normal Space action on a focused button.
        if (event.target instanceof HTMLButtonElement) return;
        setPlaying((p) => !p);
      } else return;
      event.preventDefault();
      event.stopPropagation();
    };
    window.addEventListener('keydown', onKey, true);
    return () => {
      unwatch();
      popEscapeLayer(layer);
      window.removeEventListener('keydown', onKey, true);
      document.removeEventListener('fullscreenchange', onChange);
      restoreFocus();
    };
  }, [close, count, step, stop]);

  const fail = useCallback(
    (url: string) => {
      setPrevious(null);
      setShown(null);
      setFailed(url);
      misses.current += 1;
      // A disconnected folder should not cycle through the whole album.
      if (misses.current >= Math.min(3, count)) setPlaying(false);
    },
    [count],
  );

  useEffect(() => {
    if (hidden || ready || unavailable) return;
    const img = new Image();
    img.decoding = 'async';
    let pending = true;
    const finish = (ok: boolean) => {
      if (!pending) return;
      pending = false;
      window.clearTimeout(timer);
      if (!ok) {
        img.removeAttribute?.('src');
        fail(current);
        return;
      }
      misses.current = 0;
      setPrevious(shown);
      setShown(current);
    };
    const timer = window.setTimeout(() => finish(false), LOAD_TIMEOUT);
    img.onload = () => finish(true);
    img.onerror = () => finish(false);
    img.src = current;
    return () => {
      window.clearTimeout(timer);
      img.onload = img.onerror = null;
      if (pending) {
        pending = false;
        img.removeAttribute?.('src');
      }
    };
  }, [current, fail, hidden, ready, shown, unavailable]);

  // Prefetch only one photo while playing, after the current photo is ready.
  useEffect(() => {
    if (hidden || !playing || !ready || count < 2) return;
    const next = new Image();
    next.decoding = 'async';
    next.fetchPriority = 'low';
    next.src = preview(ids[(index + 1) % count]);
    return () => {
      if (!next.complete) next.removeAttribute?.('src');
    };
  }, [hidden, playing, ready, count, ids, index]);

  useEffect(() => {
    if (count < 2 || !playing || hidden || (!ready && !unavailable)) return;
    const timer = window.setTimeout(() => step(1), unavailable ? 2500 : SLIDE_SECONDS * 1000);
    return () => window.clearTimeout(timer);
  }, [count, current, playing, ready, step, hidden, unavailable]);

  return (
    <div
      ref={rootRef}
      className="slideshow"
      role="dialog"
      aria-modal="true"
      aria-label={`Slideshow: ${title}`}
      tabIndex={-1}
    >
      {previous && previous !== shown && (
        <img
          key={previous}
          className="slideshow-image is-leaving"
          src={previous}
          alt=""
          onAnimationEnd={() => setPrevious((value) => (value === previous ? null : value))}
        />
      )}
      {shown && (
        <img
          key={shown}
          className="slideshow-image is-entering"
          src={shown}
          alt=""
          onError={() => {
            if (ready) fail(current);
          }}
        />
      )}
      {unavailable ? (
        <div className="slideshow-notice">
          <span role="status">
            Couldn’t load this photo.{!playing && count > 1 ? ' Slideshow paused.' : ''}
          </span>
          <button
            type="button"
            className="button"
            onClick={() => {
              rootRef.current?.focus({ preventScroll: true });
              setFailed(null);
            }}
          >
            Retry photo
          </button>
        </div>
      ) : (
        !ready && (
          <span className="slideshow-notice is-loading" role="status">
            Loading photo…
          </span>
        )
      )}
      <div className="slideshow-bar">
        <span className="slideshow-title">
          <span className="slideshow-name">{title}</span>
          {count > 1 && (
            <span className="slideshow-counter">
              {title && <span className="slideshow-separator"> · </span>}
              {index + 1} / {count}
            </span>
          )}
        </span>
        <div className="slideshow-controls">
          {count > 1 && (
            <>
              <button
                type="button"
                className="icon-button"
                aria-label="Previous photo"
                onClick={() => step(-1)}
              >
                <ChevronLeft size={20} />
              </button>
              <button
                type="button"
                className="icon-button"
                aria-label={playing ? 'Pause slideshow' : 'Play slideshow'}
                onClick={() => setPlaying((p) => !p)}
              >
                {playing ? <Pause size={18} /> : <Play size={18} />}
              </button>
              <button
                type="button"
                className="icon-button"
                aria-label="Next photo"
                onClick={() => step(1)}
              >
                <ChevronRight size={20} />
              </button>
            </>
          )}
          <button
            type="button"
            className="icon-button"
            aria-label="Close slideshow"
            onClick={close}
          >
            <X size={20} />
          </button>
        </div>
      </div>
    </div>
  );
}
