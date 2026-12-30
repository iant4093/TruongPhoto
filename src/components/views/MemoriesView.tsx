import React, { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { ArrowLeft, CalendarHeart, FolderOutput, MapPin, Play } from 'lucide-react';
import {
  faceThumbUrl,
  getRangeAssets,
  getTrips,
  getYearInReview,
  mediaThumbUrl,
} from '../../lib/api';
import { moveRadioSelection } from '../../lib/radioKeys';
import { plural } from '../../lib/format';
import { errorMessage, useAppStore } from '../../store/useAppStore';
import type { AssetSummary, TripSummary, YearInReviewResponse } from '../../types/api';
import { canExportToFolder, exportPhotosToFolder } from '../../lib/exportPhotos';
import { JustifiedTimeline } from '../JustifiedTimeline';
import { dialogTriggerProps } from '../../lib/dialogFocus';
import { playSlideshow } from '../Slideshow';
import { EmptyState, ViewHeader } from '../ui';

const MONTH_LABELS = ['J', 'F', 'M', 'A', 'M', 'J', 'J', 'A', 'S', 'O', 'N', 'D'];
const MONTH_NAMES = [
  'January',
  'February',
  'March',
  'April',
  'May',
  'June',
  'July',
  'August',
  'September',
  'October',
  'November',
  'December',
];

const tripDay = new Intl.DateTimeFormat(undefined, { month: 'short', day: 'numeric' });
const tripDate = new Intl.DateTimeFormat(undefined, {
  month: 'short',
  day: 'numeric',
  year: 'numeric',
});
function formatTripDates(trip: TripSummary): string {
  const start = new Date(trip.start_ms);
  const end = new Date(trip.end_ms);
  if (trip.days <= 1) return tripDate.format(start);
  const from = start.getFullYear() === end.getFullYear() ? tripDay : tripDate;
  return `${from.format(start)} – ${tripDate.format(end)}`;
}

// Keep the last successful result during background refresh. A new selection
// cancels only its own request, and a slow response cannot overwrite a later one.
function useMemoryQuery<T>(read: (signal: AbortSignal) => Promise<T>) {
  const revision = useAppStore((s) => s.libraryRevision);
  const [attempt, setAttempt] = useState(0);
  const [data, setData] = useState<T>();
  const [result, setResult] = useState<{ read: typeof read; attempt: number; error?: string }>();
  useEffect(() => {
    const controller = new AbortController();
    const { signal } = controller;
    read(signal)
      .then((value) => {
        if (signal.aborted) return;
        setData(value);
        setResult({ read, attempt });
      })
      .catch((err) => {
        if (!signal.aborted) setResult({ read, attempt, error: errorMessage(err) });
      });
    return () => controller.abort();
  }, [read, attempt, revision]);
  const loading = result?.read !== read || result.attempt !== attempt;
  return {
    data,
    setData,
    loading,
    error: loading ? undefined : result?.error,
    retry: () => setAttempt((n) => n + 1),
  };
}

const LoadError: React.FC<{ label: string; message: string; onRetry: () => void }> = ({
  label,
  message,
  onRetry,
}) => (
  <div className="error-banner error-banner-dismissible" role="alert">
    <span>
      {label} {message}
    </span>
    <button type="button" className="button" onClick={onRetry}>
      Retry
    </button>
  </div>
);

const TripCard = React.memo(function TripCard({
  trip,
  onOpen,
}: {
  trip: TripSummary;
  onOpen: (trip: TripSummary) => void;
}) {
  return (
    <button
      type="button"
      className="trip-card"
      data-trip-start={trip.start_ms}
      onClick={() => onOpen(trip)}
    >
      <img
        src={mediaThumbUrl(trip.cover.id, trip.cover.thumb_v)}
        alt=""
        loading="lazy"
        decoding="async"
      />
      <span className="trip-card-label">
        <strong>{trip.title}</strong>
        <span>
          {formatTripDates(trip)} · {trip.days > 1 ? `${trip.days} days · ` : ''}
          {plural(trip.total, 'photo')}
        </span>
      </span>
    </button>
  );
});

const TripDetail: React.FC<{ trip: TripSummary; onBack: () => void }> = ({ trip, onBack }) => {
  const back = useRef<HTMLButtonElement>(null);
  useLayoutEffect(() => {
    back.current?.focus({ preventScroll: true });
  }, []);
  const read = useCallback(
    (signal: AbortSignal) => getRangeAssets(trip.start_ms, trip.end_ms, signal),
    [trip.start_ms, trip.end_ms],
  );
  const { data, setData, loading, error, retry } = useMemoryQuery(read);
  const { items = [], truncated } = data ?? {};

  const handleAssetsUpdated = useCallback(
    (ids: string[], patch: Partial<AssetSummary>) => {
      const changed = new Set(ids);
      setData(
        (prev) =>
          prev && {
            ...prev,
            items: prev.items.map((a) => (changed.has(a.id) ? { ...a, ...patch } : a)),
          },
      );
    },
    [setData],
  );
  const handleAssetUpdated = useCallback(
    (id: string, patch: Partial<AssetSummary>) => {
      handleAssetsUpdated([id], patch);
    },
    [handleAssetsUpdated],
  );
  const handleAssetsTrashed = useCallback(
    (assetIds: string[]) => {
      const gone = new Set(assetIds);
      setData((prev) => prev && { ...prev, items: prev.items.filter((a) => !gone.has(a.id)) });
    },
    [setData],
  );

  return (
    <div>
      <div className="person-detail-header">
        <button
          ref={back}
          aria-label="Back to Memories"
          type="button"
          className="button"
          onClick={onBack}
        >
          <ArrowLeft size={14} />
          <span>Memories</span>
        </button>
      </div>
      <ViewHeader
        title={trip.title}
        subtitle={`${formatTripDates(trip)} · ${plural(data && !truncated ? items.length : trip.total, 'photo')}`}
        actions={
          items.length > 0 ? (
            <>
              {items.some((item) => item.kind !== 'video') && (
                <button
                  {...dialogTriggerProps}
                  type="button"
                  className="button button-primary"
                  onClick={() =>
                    playSlideshow(
                      items
                        .filter((a) => a.kind !== 'video')
                        .map((a) => a.id)
                        .reverse(),
                      trip.title,
                    )
                  }
                >
                  <Play size={14} />
                  <span>Slideshow</span>
                </button>
              )}
              {canExportToFolder() && (
                <button
                  type="button"
                  className="button"
                  onClick={() =>
                    void exportPhotosToFolder(
                      items.map((a) => a.id),
                      trip.title,
                    )
                  }
                >
                  <FolderOutput size={14} />
                  <span>Export</span>
                </button>
              )}
            </>
          ) : undefined
        }
      />
      {error && <LoadError label="Couldn’t load trip photos." message={error} onRetry={retry} />}
      {!loading && truncated && (
        <div className="view-subtitle" role="note">
          Showing the first {items.length.toLocaleString()} photos of this trip. Open the Timeline
          to see the rest.
        </div>
      )}
      {loading && !data ? (
        <div className="view-loading" role="status">
          Loading photos…
        </div>
      ) : items.length === 0 ? (
        !error && (
          <EmptyState
            icon={<CalendarHeart size={28} strokeWidth={1.3} />}
            title="No photos left in this trip"
          />
        )
      ) : (
        <JustifiedTimeline
          assets={items}
          onAssetUpdated={handleAssetUpdated}
          onAssetsUpdated={handleAssetsUpdated}
          onAssetsTrashed={handleAssetsTrashed}
        />
      )}
    </div>
  );
};

const YearReview: React.FC<{ review: YearInReviewResponse }> = ({ review }) => {
  const openLightbox = useAppStore((s) => s.openLightbox);
  const maxMonth = Math.max(1, ...review.months);
  const busiest = review.months.indexOf(maxMonth);
  const highlightIds = review.highlights.map((a) => a.id);
  return (
    <>
      <div className="review-stats">
        <div className="review-stat">
          <strong>{review.photos.toLocaleString()}</strong>
          <span>photos</span>
        </div>
        <div className="review-stat">
          <strong>{review.videos.toLocaleString()}</strong>
          <span>videos</span>
        </div>
        <div className="review-stat">
          <strong>{review.trips.length.toLocaleString()}</strong>
          <span>{review.trips.length === 1 ? 'trip or day out' : 'trips and days out'}</span>
        </div>
        {busiest >= 0 && review.months[busiest] > 0 && (
          <div className="review-stat">
            <strong>{MONTH_NAMES[busiest]}</strong>
            <span>busiest month</span>
          </div>
        )}
      </div>

      <div
        className="review-months"
        role="img"
        aria-label={`Photos and videos per month. ${review.months.map((count, i) => MONTH_NAMES[i] + ': ' + count.toLocaleString()).join(', ')}`}
      >
        {review.months.map((count, i) => (
          <div
            key={MONTH_NAMES[i]}
            className="review-month"
            title={`${MONTH_NAMES[i]}: ${plural(count, 'item')}`}
          >
            <div className="review-month-bar">
              <div
                style={{
                  height: `${Math.round((count / maxMonth) * 100)}%`,
                  minHeight: count ? 2 : 0,
                }}
              />
            </div>
            <span>{MONTH_LABELS[i]}</span>
          </div>
        ))}
      </div>

      {review.top_people.length > 0 && (
        <div className="review-block">
          <h3>Most photographed</h3>
          <div className="review-people">
            {review.top_people.map(({ person, photos }) => (
              <div key={person.id} className="review-person">
                <div className="person-avatar" style={{ width: 56, height: 56 }}>
                  {person.cover_face_id && (
                    <img src={faceThumbUrl(person.cover_face_id)} alt="" loading="lazy" />
                  )}
                </div>
                <span className="review-person-name">{person.name || 'Unnamed'}</span>
                <span className="review-person-count">{plural(photos, 'photo')}</span>
              </div>
            ))}
          </div>
        </div>
      )}

      {(review.top_cameras.length > 0 || review.top_places.length > 0) && (
        <div className="review-lists">
          {review.top_cameras.length > 0 && (
            <div className="review-block">
              <h3>Cameras</h3>
              <ul className="review-list">
                {review.top_cameras.map((c) => (
                  <li key={c.name}>
                    <span>{c.name}</span>
                    <span>{c.count.toLocaleString()}</span>
                  </li>
                ))}
              </ul>
            </div>
          )}
          {review.top_places.length > 0 && (
            <div className="review-block">
              <h3>
                <MapPin size={13} /> Places
              </h3>
              <ul className="review-list">
                {review.top_places.map((c) => (
                  <li key={c.name}>
                    <span>{c.name}</span>
                    <span>{c.count.toLocaleString()}</span>
                  </li>
                ))}
              </ul>
            </div>
          )}
        </div>
      )}

      {review.highlights.length > 0 && (
        <div className="review-block">
          <h3 style={{ justifyContent: 'space-between' }}>
            <span>Highlights</span>
            {review.highlights.some((item) => item.kind !== 'video') && (
              <button
                {...dialogTriggerProps}
                type="button"
                className="button"
                onClick={() =>
                  playSlideshow(
                    review.highlights
                      .filter((item) => item.kind !== 'video')
                      .map((item) => item.id),
                    `${review.year} highlights`,
                  )
                }
              >
                <Play size={13} />
                <span>Play</span>
              </button>
            )}
          </h3>
          <div className="review-highlights">
            {review.highlights.map((a, i) => (
              <button
                key={a.id}
                type="button"
                className="review-highlight"
                aria-label={a.title || `Highlight ${i + 1} of ${highlightIds.length}`}
                onClick={() => openLightbox(a.id, highlightIds)}
              >
                <img src={mediaThumbUrl(a.id, a.thumb_v)} alt="" loading="lazy" decoding="async" />
              </button>
            ))}
          </div>
        </div>
      )}
    </>
  );
};

const FIRST_TRIPS = 12;
const MORE_TRIPS = 24;

export const MemoriesView: React.FC = () => {
  const [year, setYear] = useState<number>();
  const readYear = useCallback((signal: AbortSignal) => getYearInReview(year, signal), [year]);
  const annual = useMemoryQuery(readYear);
  const outings = useMemoryQuery(getTrips);
  const [openTrip, setOpenTrip] = useState<TripSummary | null>(null);
  const [limit, setLimit] = useState(FIRST_TRIPS);
  const all = outings.data?.trips ?? [];
  const list = useRef<HTMLDivElement>(null);
  const restore = useRef<{ scroll: number; start: number } | null>(null);
  const reveal = useRef<number | null>(null);
  const showTrip = useCallback((trip: TripSummary) => {
    restore.current = {
      scroll: document.querySelector('.content-viewport')?.scrollTop ?? 0,
      start: trip.start_ms,
    };
    setOpenTrip(trip);
  }, []);
  useLayoutEffect(() => {
    const viewport = document.querySelector('.content-viewport');
    if (openTrip) {
      if (viewport) viewport.scrollTop = 0;
    } else if (restore.current) {
      const { scroll, start } = restore.current;
      restore.current = null;
      if (viewport) viewport.scrollTop = scroll;
      const card = list.current?.querySelector<HTMLButtonElement>(`[data-trip-start="${start}"]`);
      (card ?? list.current)?.focus({ preventScroll: true });
    }
  }, [openTrip]);

  useLayoutEffect(() => {
    if (reveal.current === null) return;
    list.current
      ?.querySelector<HTMLButtonElement>(`[data-trip-start="${reveal.current}"]`)
      ?.focus();
    reveal.current = null;
  }, [limit]);

  const years = annual.data?.years ?? [];
  const selected = year ?? annual.data?.year;
  // Deleting the last item in a year can also remove that year from the selector.
  useEffect(() => {
    if (
      year !== undefined &&
      !annual.loading &&
      !annual.error &&
      annual.data &&
      !annual.data.years.includes(year)
    )
      setYear(undefined);
  }, [year, annual.loading, annual.error, annual.data]);

  if (openTrip) return <TripDetail trip={openTrip} onBack={() => setOpenTrip(null)} />;

  return (
    <div ref={list} tabIndex={-1}>
      <ViewHeader title="Memories" />
      <section className="memories-section" aria-label="Year in review">
        {years.length > 0 && (
          <div className="memories-section-head">
            <h2>{selected} in review</h2>
            <div className="year-chips" role="radiogroup" aria-label="Year">
              {years.map((y) => (
                <button
                  key={y}
                  type="button"
                  role="radio"
                  aria-checked={y === selected}
                  tabIndex={y === selected ? 0 : -1}
                  onKeyDown={moveRadioSelection}
                  className={`year-chip${y === selected ? ' is-active' : ''}`}
                  onClick={() => {
                    if (y !== selected) setYear(y);
                  }}
                >
                  {y}
                </button>
              ))}
            </div>
          </div>
        )}
        {annual.error && (
          <LoadError
            label="Couldn’t load the year in review."
            message={annual.error}
            onRetry={annual.retry}
          />
        )}
        {annual.loading ? (
          <div className="view-loading" role="status">
            {year === undefined ? 'Gathering memories…' : `Loading ${year}…`}
          </div>
        ) : annual.data && years.length > 0 && annual.data.year === selected ? (
          <YearReview review={annual.data} />
        ) : !annual.error && !outings.loading && !outings.error && all.length === 0 ? (
          <EmptyState
            icon={<CalendarHeart size={28} strokeWidth={1.3} />}
            title="No memories yet"
          />
        ) : null}
      </section>

      {outings.error && (
        <LoadError label="Couldn’t load trips." message={outings.error} onRetry={outings.retry} />
      )}
      {outings.loading && !annual.loading && (
        <div className="view-loading" role="status">
          Loading trips…
        </div>
      )}
      {all.length > 0 && (
        <section className="memories-section" aria-label="Trips and days out">
          <div className="memories-section-head">
            <h2>Trips and days out</h2>
            {limit > FIRST_TRIPS && all.length > FIRST_TRIPS && (
              <button
                type="button"
                className="button"
                onClick={() => {
                  reveal.current = all[0].start_ms;
                  setLimit(FIRST_TRIPS);
                }}
              >
                Show fewer
              </button>
            )}
          </div>
          <div className="trip-grid">
            {all.slice(0, limit).map((trip) => (
              <TripCard key={`${trip.start_ms}-${trip.end_ms}`} trip={trip} onOpen={showTrip} />
            ))}
          </div>
          {all.length > limit && (
            <button
              type="button"
              className="button more-trips"
              onClick={() => {
                reveal.current = all[limit].start_ms;
                setLimit((n) => n + MORE_TRIPS);
              }}
            >
              Show more trips ({limit.toLocaleString()} of {all.length.toLocaleString()})
            </button>
          )}
        </section>
      )}
    </div>
  );
};
