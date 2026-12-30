import React, { useEffect, useState } from 'react';
import { Play, X } from 'lucide-react';
import { getOnThisDay, mediaThumbUrl } from '../lib/api';
import { getSetting, setSetting } from '../lib/appSettings';
import { observeAssetsTrashed } from '../lib/assetPatches';
import { observeVisibility, pageHidden } from '../lib/pageVisibility';
import { plural } from '../lib/format';
import { useAppStore } from '../store/useAppStore';
import type { OnThisDayYear } from '../types/api';
import { dialogTriggerProps } from '../lib/dialogFocus';
import { playSlideshow } from './Slideshow';

/** In settings.json; the old web view key is brought over once in main.tsx. */
export const DISMISS_KEY = 'ui.onThisDay.hiddenDate';

const localDateKey = (d: Date) =>
  `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`;

/** `years` without the trashed photos (a year left with none goes); `years` itself if none shown. */
export function dropTrashedFromYears(
  years: OnThisDayYear[],
  trashedIds: string[],
): OnThisDayYear[] {
  const trashed = new Set(trashedIds);
  if (!years.some((y) => y.items.some((a) => trashed.has(a.id)))) return years;
  return years
    .map((y) => {
      const items = y.items.filter((a) => !trashed.has(a.id));
      const removed = y.items.length - items.length;
      return removed === 0 ? y : { ...y, items, total: Math.max(items.length, y.total - removed) };
    })
    .filter((y) => y.items.length > 0);
}

/** "On this day" memories: photos from today's date in earlier years, above the timeline. */
export const OnThisDay: React.FC = () => {
  const openLightbox = useAppStore((s) => s.openLightbox);
  const libraryRevision = useAppStore((s) => s.libraryRevision);
  const [years, setYears] = useState<OnThisDayYear[]>([]);
  const [date, setDate] = useState(() => new Date());
  const [dismissed, setDismissed] = useState(() => getSetting<string | null>(DISMISS_KEY, null));
  const day = localDateKey(date);
  const hidden = dismissed === day;

  useEffect(() => {
    let timer: number | undefined;
    let pending: AbortController | undefined;
    let loaded = false;

    const refresh = () => {
      window.clearTimeout(timer);
      if (pageHidden()) {
        pending?.abort();
        pending = undefined;
        return;
      }
      const now = new Date();
      if (day !== localDateKey(now)) {
        setYears([]);
        setDate(now);
        return;
      }
      // Recompute local midnight on resume, including across a daylight-saving change.
      const tomorrow = new Date(now.getFullYear(), now.getMonth(), now.getDate() + 1);
      timer = window.setTimeout(refresh, Math.max(1, tomorrow.getTime() - now.getTime()));
      if (hidden || loaded || pending) return;
      pending = new AbortController();
      const { signal } = pending;
      getOnThisDay(now, signal)
        .then((res) => {
          if (signal.aborted) return;
          loaded = true;
          const list = Array.isArray(res?.years) ? res.years : [];
          setYears(list.filter((y) => Array.isArray(y?.items) && y.items.length > 0));
        })
        .catch(() => {
          if (!signal.aborted) setYears([]);
        })
        .finally(() => {
          if (!signal.aborted) pending = undefined;
        });
    };
    refresh();
    const unsubscribe = observeVisibility(refresh);
    return () => {
      unsubscribe();
      window.clearTimeout(timer);
      pending?.abort();
    };
  }, [day, hidden, libraryRevision]);

  // Photos trashed in place (the timeline doesn't reload for them) leave here too.
  useEffect(
    () => observeAssetsTrashed((ids) => setYears((prev) => dropTrashedFromYears(prev, ids))),
    [],
  );

  if (hidden || years.length === 0) return null;

  const today = date.toLocaleDateString(undefined, { month: 'long', day: 'numeric' });

  return (
    <section className="on-this-day" aria-label="On this day">
      <div className="on-this-day-head">
        <span className="on-this-day-title">On this day · {today}</span>
        {years.some((year) => year.items.some((item) => item.kind !== 'video')) && (
          <button
            {...dialogTriggerProps}
            type="button"
            className="icon-button"
            aria-label="Play On this day as a slideshow"
            title="Play as a slideshow"
            style={{ marginLeft: 'auto' }}
            onClick={() =>
              playSlideshow(
                years
                  .slice()
                  .reverse()
                  .flatMap((y) =>
                    y.items
                      .filter((a) => a.kind !== 'video')
                      .map((a) => a.id)
                      .reverse(),
                  ),
                `On this day · ${today}`,
              )
            }
          >
            <Play size={14} />
          </button>
        )}
        <button
          type="button"
          className="icon-button"
          aria-label="Hide On this day until tomorrow"
          title="Hide until tomorrow"
          onClick={() => {
            setSetting(DISMISS_KEY, day);
            setDismissed(day);
            setYears([]);
          }}
        >
          <X size={14} />
        </button>
      </div>
      <div className="on-this-day-list">
        {years.map((y) => {
          const ids = y.items.map((a) => a.id);
          const cover = y.items.find((a) => a.is_favorite) ?? y.items[0];
          return (
            <button
              key={y.year}
              type="button"
              className="on-this-day-card"
              aria-label={`${plural(y.years_ago, 'year')} ago, ${plural(y.total, 'photo')}`}
              onClick={() => openLightbox(cover.id, ids)}
            >
              <img
                src={mediaThumbUrl(cover.id, cover.thumb_v)}
                alt=""
                loading="lazy"
                decoding="async"
              />
              <span className="on-this-day-label">
                <strong>{y.years_ago === 1 ? '1 year ago' : `${y.years_ago} years ago`}</strong>
                <span>
                  {y.year} · {plural(y.total, 'photo')}
                </span>
              </span>
            </button>
          );
        })}
      </div>
    </section>
  );
};
