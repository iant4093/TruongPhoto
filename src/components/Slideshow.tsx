import React, { useCallback, useEffect, useRef, useState } from 'react';
import { ChevronLeft, ChevronRight, Pause, Play, X } from 'lucide-react';
import { create } from 'zustand';
import { mediaPreviewUrl } from '../lib/api';
import { sizedPreviewUrl } from './lightbox/lightboxCache';

/** Seconds each photo stays on screen. */
const SLIDE_SECONDS = 4;

interface SlideshowState {
  ids: string[];
  title: string;
  start: (ids: string[], title: string) => void;
  stop: () => void;
}

/** Global slideshow controller: any view can start a slideshow of a list of photos. */
export const useSlideshow = create<SlideshowState>((set) => ({
  ids: [],
  title: '',
  start: (ids, title) => set({ ids: ids.filter(Boolean), title }),
  stop: () => set({ ids: [], title: '' }),
}));

/** Starts a slideshow (oldest first, as memories are usually told). */
export function playSlideshow(ids: string[], title: string): void {
  if (ids.length === 0) return;
  useSlideshow.getState().start(ids, title);
}

function preload(url: string): void {
  if (typeof Image === 'undefined') return;
  const img = new Image();
  img.decoding = 'async';
  img.src = url;
}

/** Full-screen slideshow with crossfades; mounted once at the app root. */
export const SlideshowHost: React.FC = () => {
  const ids = useSlideshow((s) => s.ids);
  const title = useSlideshow((s) => s.title);
  const stop = useSlideshow((s) => s.stop);
  const [index, setIndex] = useState(0);
  const [playing, setPlaying] = useState(true);
  const [shown, setShown] = useState<string | null>(null);
  const [previous, setPrevious] = useState<string | null>(null);
  const rootRef = useRef<HTMLDivElement | null>(null);
  const shownRef = useRef<string | null>(null);

  const count = ids.length;
  const step = useCallback(
    (delta: number) => setIndex((i) => (count === 0 ? 0 : (i + delta + count) % count)),
    [count],
  );

  useEffect(() => {
    setIndex(0);
    setPlaying(true);
    setShown(null);
    setPrevious(null);
    shownRef.current = null;
    if (ids.length > 0) {
      rootRef.current?.focus();
      const el = document.documentElement;
      if (typeof el.requestFullscreen === 'function' && !document.fullscreenElement) {
        el.requestFullscreen().catch(() => {});
      }
    }
  }, [ids]);

  // Swap in the next photo only once it has loaded, so slides crossfade without flashing.
  useEffect(() => {
    if (count === 0) return;
    const url = sizedPreviewUrl(mediaPreviewUrl(ids[index]));
    const img = new Image();
    img.decoding = 'async';
    let cancelled = false;
    const show = () => {
      if (cancelled) return;
      setPrevious(shownRef.current);
      shownRef.current = url;
      setShown(url);
    };
    img.onload = show;
    img.onerror = show;
    img.src = url;
    preload(sizedPreviewUrl(mediaPreviewUrl(ids[(index + 1) % count])));
    return () => {
      cancelled = true;
    };
  }, [count, ids, index]);

  // Held while the window is hidden (closed to the tray, a phone tab in the background), so
  // photos aren't loaded for nobody and the show carries on where it was left.
  const [pageHidden, setPageHidden] = useState(() => document.hidden);
  useEffect(() => {
    if (count === 0) return;
    const onVisibilityChange = () => setPageHidden(document.hidden);
    onVisibilityChange();
    document.addEventListener('visibilitychange', onVisibilityChange);
    return () => document.removeEventListener('visibilitychange', onVisibilityChange);
  }, [count]);

  useEffect(() => {
    if (count === 0 || !playing || !shown || pageHidden) return;
    const t = window.setTimeout(() => step(1), SLIDE_SECONDS * 1000);
    return () => window.clearTimeout(t);
  }, [count, playing, shown, step, pageHidden]);

  const close = useCallback(() => {
    if (document.fullscreenElement) document.exitFullscreen().catch(() => {});
    stop();
  }, [stop]);

  // Browsers use the first Escape to leave fullscreen without passing the key on, so leaving
  // fullscreen also ends the slideshow.
  useEffect(() => {
    if (count === 0) return;
    let wasFullscreen = Boolean(document.fullscreenElement);
    const onChange = () => {
      if (wasFullscreen && !document.fullscreenElement) stop();
      wasFullscreen = Boolean(document.fullscreenElement);
    };
    document.addEventListener('fullscreenchange', onChange);
    return () => document.removeEventListener('fullscreenchange', onChange);
  }, [count, stop]);

  useEffect(() => {
    if (count === 0) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') close();
      else if (e.key === 'ArrowRight') step(1);
      else if (e.key === 'ArrowLeft') step(-1);
      else if (e.key === ' ') {
        e.preventDefault();
        setPlaying((p) => !p);
      } else return;
      e.stopPropagation();
    };
    window.addEventListener('keydown', onKey, true);
    return () => window.removeEventListener('keydown', onKey, true);
  }, [close, count, step]);

  if (count === 0) return null;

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
        <img key={previous} className="slideshow-image is-leaving" src={previous} alt="" />
      )}
      {shown && <img key={shown} className="slideshow-image is-entering" src={shown} alt="" />}
      <div className="slideshow-bar">
        <span className="slideshow-title">
          {title} · {index + 1} / {count}
        </span>
        <div className="row" style={{ gap: 4 }}>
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
};
