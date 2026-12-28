import React, { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { ArrowLeft, CalendarHeart, FolderOutput, MapPin, Play } from 'lucide-react';
import {
  faceThumbUrl,
  getRangeAssets,
  getTrips,
  getYearInReview,
  mediaThumbUrl,
} from '../../lib/api';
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

function formatTripDates(trip: TripSummary): string {
  const start = new Date(trip.start_ms);
  const end = new Date(trip.end_ms);
  const sameYear = start.getFullYear() === end.getFullYear();
  const startText = start.toLocaleDateString(undefined, {
    month: 'short',
    day: 'numeric',
    ...(sameYear ? {} : { year: 'numeric' }),
  });
  if (trip.days <= 1) {
    return start.toLocaleDateString(undefined, { month: 'short', day: 'numeric', year: 'numeric' });
  }
  const endText = end.toLocaleDateString(undefined, {
    month: 'short',
    day: 'numeric',
    year: 'numeric',
  });
  return `${startText} – ${endText}`;
}

const TripCard: React.FC<{ trip: TripSummary; onOpen: (trip: TripSummary) => void }> = ({
  trip,
  onOpen,
}) => (
  <button type="button" className="trip-card" onClick={() => onOpen(trip)}>
    <img src={mediaThumbUrl(trip.cover.id)} alt="" loading="lazy" decoding="async" />
    <span className="trip-card-label">
      <strong>{trip.title}</strong>
      <span>
        {formatTripDates(trip)} · {trip.days > 1 ? `${trip.days} days · ` : ''}
        {plural(trip.total, 'photo')}
      </span>
    </span>
  </button>
);

const TripDetail: React.FC<{ trip: TripSummary; onBack: () => void }> = ({ trip, onBack }) => {
  const [items, setItems] = useState<AssetSummary[]>([]);
  const [truncated, setTruncated] = useState(false);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const libraryRevision = useAppStore((s) => s.libraryRevision);

  // Reloaded quietly when the library changes (the first load shows "Loading photos…").
  useEffect(() => {
    let cancelled = false;
    getRangeAssets(trip.start_ms, trip.end_ms)
      .then((res) => {
        if (cancelled) return;
        setItems(res.items);
        setTruncated(Boolean(res.truncated));
        setError(null);
      })
      .catch((err) => {
        if (!cancelled) setError(errorMessage(err));
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [trip.end_ms, trip.start_ms, libraryRevision]);

  const handleAssetsUpdated = useCallback((ids: string[], patch: Partial<AssetSummary>) => {
    const changed = new Set(ids);
    setItems((prev) => prev.map((a) => (changed.has(a.id) ? { ...a, ...patch } : a)));
  }, []);
  const handleAssetUpdated = useCallback(
    (id: string, patch: Partial<AssetSummary>) => {
      handleAssetsUpdated([id], patch);
    },
    [handleAssetsUpdated],
  );
  const handleAssetsTrashed = useCallback((assetIds: string[]) => {
    const gone = new Set(assetIds);
    setItems((prev) => prev.filter((a) => !gone.has(a.id)));
  }, []);

  return (
    <div>
      <div className="person-detail-header">
        <button type="button" className="button" onClick={onBack}>
          <ArrowLeft size={14} />
          <span>Memories</span>
        </button>
      </div>
      <ViewHeader
        title={trip.title}
        subtitle={`${formatTripDates(trip)} · ${plural(trip.total, 'photo')}`}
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
      {error && (
        <div className="error-banner" role="alert">
          {error}
        </div>
      )}
      {!loading && truncated && (
        <div className="view-subtitle" role="note">
          Showing the first {items.length.toLocaleString()} photos of this trip. Open the Timeline
          to see the rest.
        </div>
      )}
      {loading ? (
        <div className="view-loading" role="status">
          Loading photos…
        </div>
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

export const MemoriesView: React.FC = () => {
  const openLightbox = useAppStore((s) => s.openLightbox);
  const libraryRevision = useAppStore((s) => s.libraryRevision);
  const [review, setReview] = useState<YearInReviewResponse | null>(null);
  const [year, setYear] = useState<number | undefined>(undefined);
  const [trips, setTrips] = useState<TripSummary[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [openTrip, setOpenTrip] = useState<TripSummary | null>(null);
  const [showAllTrips, setShowAllTrips] = useState(false);

  // Only the latest request may update the page (switching years quickly must never show one
  // year's review under another).
  const loadSeqRef = useRef(0);
  const load = useCallback(async () => {
    const seq = ++loadSeqRef.current;
    setError(null);
    try {
      const [r, t] = await Promise.all([getYearInReview(year), getTrips()]);
      if (seq !== loadSeqRef.current) return;
      setReview(r);
      setTrips(Array.isArray(t?.trips) ? t.trips : []);
    } catch (err) {
      if (seq !== loadSeqRef.current) return;
      setError(errorMessage(err));
    } finally {
      if (seq === loadSeqRef.current) setLoading(false);
    }
  }, [year]);

  useEffect(() => {
    void load();
  }, [load, libraryRevision]);

  // A trip opens at the top; Back returns to where Memories was scrolled.
  const listScrollTopRef = useRef(0);
  const showTrip = useCallback((trip: TripSummary) => {
    listScrollTopRef.current = document.querySelector('.content-viewport')?.scrollTop ?? 0;
    setOpenTrip(trip);
  }, []);
  useLayoutEffect(() => {
    const viewport = document.querySelector('.content-viewport');
    if (viewport) viewport.scrollTop = openTrip ? 0 : listScrollTopRef.current;
  }, [openTrip]);

  if (openTrip) {
    return <TripDetail trip={openTrip} onBack={() => setOpenTrip(null)} />;
  }

  const maxMonth = Math.max(1, ...(review?.months ?? [0]));
  const busiest = review?.months.indexOf(Math.max(...(review?.months ?? [0]))) ?? -1;
  const highlightIds = review?.highlights.map((a) => a.id) ?? [];
  const visibleTrips = showAllTrips ? trips : trips.slice(0, 12);

  return (
    <div>
      <ViewHeader title="Memories" />

      {error && (
        <div className="error-banner error-banner-dismissible" role="alert">
          <span>{error}</span>
          <button type="button" className="button" onClick={() => void load()}>
            Retry
          </button>
        </div>
      )}

      {loading ? (
        <div className="view-loading" role="status">
          Gathering memories…
        </div>
      ) : !review || review.years.length === 0 ? (
        <EmptyState icon={<CalendarHeart size={28} strokeWidth={1.3} />} title="No memories yet" />
      ) : (
        <>
          <section className="memories-section" aria-label="Year in review">
            <div className="memories-section-head">
              <h2>{review.year} in review</h2>
              <div className="year-chips" role="tablist" aria-label="Year">
                {review.years.map((y) => (
                  <button
                    key={y}
                    type="button"
                    role="tab"
                    aria-selected={y === review.year}
                    className={`year-chip${y === review.year ? ' is-active' : ''}`}
                    onClick={() => setYear(y)}
                  >
                    {y}
                  </button>
                ))}
              </div>
            </div>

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

            <div className="review-months" aria-label="Photos per month">
              {review.months.map((count, i) => (
                <div
                  key={MONTH_NAMES[i]}
                  className="review-month"
                  title={`${MONTH_NAMES[i]}: ${plural(count, 'photo')}`}
                >
                  <div className="review-month-bar">
                    <div style={{ height: `${Math.round((count / maxMonth) * 100)}%` }} />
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
                  {review.highlights.map((a) => (
                    <button
                      key={a.id}
                      type="button"
                      className="review-highlight"
                      aria-label={a.title || 'Highlight photo'}
                      onClick={() => openLightbox(a.id, highlightIds)}
                    >
                      <img src={mediaThumbUrl(a.id)} alt="" loading="lazy" decoding="async" />
                    </button>
                  ))}
                </div>
              </div>
            )}
          </section>

          {trips.length > 0 && (
            <section className="memories-section" aria-label="Trips and days out">
              <div className="memories-section-head">
                <h2>Trips and days out</h2>
                {trips.length > 12 && (
                  <button
                    type="button"
                    className="button"
                    onClick={() => setShowAllTrips((v) => !v)}
                  >
                    {showAllTrips ? 'Show fewer' : `Show all ${trips.length}`}
                  </button>
                )}
              </div>
              <div className="trip-grid">
                {visibleTrips.map((trip) => (
                  <TripCard key={`${trip.start_ms}-${trip.end_ms}`} trip={trip} onOpen={showTrip} />
                ))}
              </div>
            </section>
          )}
        </>
      )}
    </div>
  );
};
