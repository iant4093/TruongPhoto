import { FaceReview } from './FaceReview';
import React, { useCallback, useEffect, useMemo, useState } from 'react';
import { Download, Plus, RefreshCw, Star, X } from 'lucide-react';
import {
  addAssetTag,
  getAssetDetail,
  mediaOriginalUrl,
  refreshOriginalFile,
  removeAssetTag,
  updateAssetOverrides,
} from '../lib/api';
import { publishAssetPatch } from '../lib/assetPatches';
import { formatBytes, formatDateTime } from '../lib/format';
import { profileGeneration } from '../lib/profileCache';
import { confirmAction, notifyError, notifySuccess } from '../store/feedback';
import { errorMessage, useAppStore } from '../store/useAppStore';
import type { AssetDetail, AssetFileView, MediaTagView } from '../types/api';
import { HistogramChart } from './HistogramChart';
import { Badge } from './ui';

export interface AssetInspectorProps {
  assetId: string;
  initialDetail?: AssetDetail | null;
  loadingInitialDetail?: boolean;
  initialError?: string | null;
  retryInitialDetail?: () => void;
  onAssetUpdated?: (detail: AssetDetail) => void;
}

function formatShutterSpeed(sec: number | null): string | null {
  if (sec === null || !Number.isFinite(sec) || sec <= 0) return null;
  if (sec >= 1) return `${Number(sec.toFixed(2))}s`;
  const recip = Math.round(1 / sec);
  return `1/${recip}s`;
}

function formatDurationMs(ms: number | null | undefined): string | null {
  if (ms === null || ms === undefined || !Number.isFinite(ms) || ms < 0) return null;
  const totalSec = Math.round(ms / 1000);
  const hours = Math.floor(totalSec / 3600);
  const mins = Math.floor((totalSec % 3600) / 60);
  const secs = totalSec % 60;
  if (hours > 0) {
    return `${hours}:${String(mins).padStart(2, '0')}:${String(secs).padStart(2, '0')}`;
  }
  return `${mins}:${String(secs).padStart(2, '0')}`;
}

function toDatetimeLocalValue(ms: number | null | undefined): string {
  if (!ms || !Number.isFinite(ms) || ms <= 0) return '';
  const d = new Date(ms);
  if (Number.isNaN(d.getTime())) return '';
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

/** The info form's values as loaded from a photo (overrides first, then the photo's own data). */
function formValuesFromDetail(next: AssetDetail) {
  return {
    title: next.overrides?.title ?? next.summary.title ?? '',
    description: next.overrides?.description ?? '',
    captureInput: toDatetimeLocalValue(next.overrides?.capture_at_ms ?? next.summary.capture_at_ms),
    rating: next.overrides?.rating ?? next.summary.rating ?? 0,
    geoCity:
      next.overrides?.geo_city ??
      next.photo_meta?.geo_city ??
      next.video_meta?.geo_city ??
      next.summary.geo_city ??
      '',
    geoCountry:
      next.overrides?.geo_country ??
      next.photo_meta?.geo_country ??
      next.video_meta?.geo_country ??
      next.summary.geo_country ??
      '',
  };
}

const AssetInspectorView: React.FC<AssetInspectorProps> = ({
  assetId,
  initialDetail = null,
  loadingInitialDetail = false,
  initialError,
  retryInitialDetail,
  onAssetUpdated,
}) => {
  const user = useAppStore((s) => s.user);
  const bumpLibraryRevision = useAppStore((s) => s.bumpLibraryRevision);
  const canEdit = user?.role === 'admin' || user?.role === 'contributor';

  const [detail, setDetail] = useState<AssetDetail | null>(
    initialDetail && initialDetail.summary.id === assetId ? initialDetail : null,
  );
  const [loading, setLoading] = useState<boolean>(
    !(initialDetail && initialDetail.summary.id === assetId),
  );
  const [error, setError] = useState<string | null>(null);
  const [attempt, setAttempt] = useState(0);

  // Override form state
  const [title, setTitle] = useState('');
  const [description, setDescription] = useState('');
  const [captureInput, setCaptureInput] = useState('');
  const [rating, setRating] = useState<number>(0);
  const [geoCity, setGeoCity] = useState('');
  const [geoCountry, setGeoCountry] = useState('');
  // The photo a save is running for (busy state belongs to that photo, not the panel).
  const [savingOverridesFor, setSavingOverridesFor] = useState<string | null>(null);
  const savingOverrides = savingOverridesFor === assetId;

  // Tag state
  const [tagInput, setTagInput] = useState('');
  // A half-typed tag belongs to the photo it was typed on.
  useEffect(() => {
    setTagInput('');
  }, [assetId]);
  const [tagBusyFor, setTagBusyFor] = useState<string | null>(null);
  const tagBusy = tagBusyFor === assetId;

  // A refreshed file or a newer copy of a cached detail may arrive mid-edit.
  // Only keep the fields the user changed. Keeping the whole form would save
  // the old date, rating or location as overrides when just editing the title.
  const formBaseRef = React.useRef<{
    id: string;
    fields: ReturnType<typeof formValuesFromDetail>;
  } | null>(null);
  const syncFormFromDetail = useCallback((next: AssetDetail, saved = false) => {
    const id = next.summary.id;
    const previous = formBaseRef.current;
    const base = !saved && previous?.id === id ? previous.fields : null;
    const fields = formValuesFromDetail(next);
    formBaseRef.current = { id, fields };
    setTitle((value) => (base && value !== base.title ? value : fields.title));
    setDescription((value) => (base && value !== base.description ? value : fields.description));
    setCaptureInput((value) => (base && value !== base.captureInput ? value : fields.captureInput));
    setRating((value) => (base && value !== base.rating ? value : fields.rating));
    setGeoCity((value) => (base && value !== base.geoCity ? value : fields.geoCity));
    setGeoCountry((value) => (base && value !== base.geoCountry ? value : fields.geoCountry));
  }, []);

  useEffect(() => {
    if (initialDetail && initialDetail.summary.id === assetId) {
      setDetail(initialDetail);
      setLoading(false);
      setError(null);
      syncFormFromDetail(initialDetail);
      return;
    }

    // Parent (e.g. Lightbox) is already fetching this asset; wait for initialDetail instead of double-fetching.
    if (loadingInitialDetail || retryInitialDetail) {
      setLoading(loadingInitialDetail || !initialError);
      setError(initialError ?? null);
      return;
    }

    let active = true;
    setLoading(true);
    setError(null);

    const controller = new AbortController();
    void getAssetDetail(assetId, controller.signal)
      .then((res) => {
        if (!active) return;
        setDetail(res);
        syncFormFromDetail(res);
        setLoading(false);
      })
      .catch((err) => {
        if (!active) return;
        setError(errorMessage(err));
        setLoading(false);
      });

    return () => {
      active = false;
      controller.abort();
    };
  }, [
    assetId,
    initialDetail,
    initialError,
    retryInitialDetail,
    loadingInitialDetail,
    syncFormFromDetail,
    attempt,
  ]);

  const activeDetail = detail && detail.summary.id === assetId ? detail : null;

  const activeTags = useMemo<MediaTagView[]>(() => {
    if (!activeDetail) return [];
    return activeDetail.tags.filter((t) => t.state === 'active');
  }, [activeDetail]);

  const currentDetail = React.useRef(activeDetail);
  currentDetail.current = activeDetail;
  const activeAssetIdRef = React.useRef(assetId);
  activeAssetIdRef.current = assetId;

  const [checkingFile, setCheckingFile] = useState<string | null>(null);
  const checkingThisAsset =
    !!checkingFile && activeDetail?.files.some((f) => f.id === checkingFile);
  const savingDetails = savingOverrides || tagBusy || checkingThisAsset;
  const refreshFromDisk = async (file: AssetFileView) => {
    if (user?.role !== 'admin' || file.is_missing || checkingFile || savingDetails) return;
    const target = assetId;
    const epoch = profileGeneration();
    const name = file.rel_path.split(/[\\/]/).pop() || 'this file';
    const raw = file.file_role === 'primary' && file.mime_type?.startsWith('image/x-');
    const action = raw
      ? `Rebuild the preview and read camera details from “${name}” even if the file hasn’t changed.`
      : `Check “${name}” for changes. If the file changed or we can’t confirm a match, TruongPhoto rebuilds its preview and reads its metadata again.`;
    const ok = await confirmAction(
      'Refresh from disk?',
      'Refresh file',
      `${action} You may need to review faces and indexed text. Your original, favorites, albums and saved edits stay intact.`,
      'primary',
    );
    if (!ok || profileGeneration() !== epoch || activeAssetIdRef.current !== target) return;
    setCheckingFile(file.id);
    try {
      const { changed } = await refreshOriginalFile(target, file.id);
      if (profileGeneration() !== epoch) return;
      if (!changed) {
        notifySuccess('The original matches the saved file');
        return;
      }
      bumpLibraryRevision();
      if (activeAssetIdRef.current === target) {
        try {
          const updated = await getAssetDetail(target);
          if (profileGeneration() !== epoch) return;
          if (activeAssetIdRef.current === target) {
            setDetail(updated);
            syncFormFromDetail(updated);
            onAssetUpdated?.(updated);
          }
        } catch {
          if (profileGeneration() === epoch)
            notifyError(new Error('File refreshed. Reopen it to see the new details.'));
          return;
        }
      }
      notifySuccess('Refreshed from disk');
    } catch (err) {
      if (profileGeneration() === epoch) notifyError(err, 'Could not refresh this file');
    } finally {
      setCheckingFile((cur) => (cur === file.id ? null : cur));
    }
  };

  const handleSaveOverrides = async (event: React.FormEvent) => {
    event.preventDefault();
    if (!canEdit || !activeDetail || savingDetails) return;
    const targetAssetId = assetId;
    const epoch = profileGeneration();

    // Only fields the user actually changed are sent: the form is pre-filled from the photo's
    // own data (the date box drops seconds), and re-sending it would quietly turn camera
    // values into manual overrides.
    const base = formValuesFromDetail(activeDetail);
    const fields: Record<string, string | number | null> = {};
    if (captureInput !== base.captureInput) {
      if (captureInput.trim()) {
        const parsed = new Date(captureInput).getTime();
        if (Number.isNaN(parsed)) {
          notifyError(new Error('Invalid capture date/time.'));
          return;
        }
        fields.capture_at_ms = parsed;
      } else {
        fields.capture_at_ms = null;
      }
    }
    const text = (key: string, value: string, before: string) => {
      if (value.trim() !== before.trim()) fields[key] = value.trim() || null;
    };
    text('title', title, base.title);
    text('description', description, base.description);
    text('geo_city', geoCity, base.geoCity);
    text('geo_country', geoCountry, base.geoCountry);
    if (rating !== base.rating) fields.rating = rating > 0 ? rating : null;
    if (Object.keys(fields).length === 0) {
      notifySuccess('Nothing changed');
      return;
    }

    setSavingOverridesFor(targetAssetId);
    try {
      // Emptied fields must be named explicitly, or the server keeps the old value.
      const clear = Object.entries(fields)
        .filter(([, v]) => v === null)
        .map(([k]) => k);
      const updated = await updateAssetOverrides(targetAssetId, { ...fields, clear });
      if (profileGeneration() !== epoch) return;
      if (activeAssetIdRef.current === targetAssetId) {
        setDetail(updated);
        syncFormFromDetail(updated, true);
        onAssetUpdated?.(updated);
      }
      if ('capture_at_ms' in fields) {
        // A new date moves the photo in the timeline, so the grids reload.
        bumpLibraryRevision();
      } else {
        const { title, rating, geo_city, geo_country } = updated.summary;
        publishAssetPatch(targetAssetId, { title, rating, geo_city, geo_country });
      }
      notifySuccess('Saved metadata overrides');
    } catch (err) {
      if (profileGeneration() === epoch) notifyError(err, 'Could not save overrides');
    } finally {
      // Always clear: moving to the next photo mid-save must not leave the panel stuck.
      setSavingOverridesFor((cur) => (cur === targetAssetId ? null : cur));
    }
  };

  // Search results (and smart albums) filtered by tag, or by text that can match a tag, re-run.
  const refreshTagSearch = () => {
    const { searchActive, searchSimilarTo, searchRequest } = useAppStore.getState();
    if (!searchActive || searchSimilarTo) return;
    if ((searchRequest.tags?.length ?? 0) > 0 || searchRequest.query?.trim()) {
      bumpLibraryRevision();
    }
  };

  const handleAddTag = async (event: React.FormEvent) => {
    event.preventDefault();
    const cleaned = tagInput.trim();
    if (!canEdit || !cleaned || !activeDetail || savingDetails) return;
    const targetAssetId = assetId;
    const epoch = profileGeneration();
    setTagBusyFor(targetAssetId);
    try {
      const nextTags = await addAssetTag(targetAssetId, cleaned);
      if (profileGeneration() !== epoch) return;
      if (currentDetail.current?.summary.id === targetAssetId) {
        const updated = { ...currentDetail.current, tags: nextTags };
        setDetail(updated);
        onAssetUpdated?.(updated);
        setTagInput('');
      }
      refreshTagSearch();
      notifySuccess(`Added tag "${cleaned}"`);
    } catch (err) {
      if (profileGeneration() === epoch) notifyError(err, 'Could not add tag');
    } finally {
      // Always clear: moving to the next photo mid-save must not leave the panel stuck.
      setTagBusyFor((cur) => (cur === targetAssetId ? null : cur));
    }
  };

  const handleRemoveTag = async (tag: string) => {
    if (!canEdit || !activeDetail || savingDetails) return;
    const targetAssetId = assetId;
    const epoch = profileGeneration();
    setTagBusyFor(targetAssetId);
    try {
      const nextTags = await removeAssetTag(targetAssetId, tag);
      if (profileGeneration() !== epoch) return;
      if (currentDetail.current?.summary.id === targetAssetId) {
        const updated = { ...currentDetail.current, tags: nextTags };
        setDetail(updated);
        onAssetUpdated?.(updated);
      }
      refreshTagSearch();
      notifySuccess(`Removed tag "${tag}"`);
    } catch (err) {
      if (profileGeneration() === epoch) notifyError(err, 'Could not remove tag');
    } finally {
      // Always clear: moving to the next photo mid-save must not leave the panel stuck.
      setTagBusyFor((cur) => (cur === targetAssetId ? null : cur));
    }
  };

  // While the next photo's details load, keep the previous ones on screen (dimmed, not
  // interactive) instead of collapsing the panel to a loading line and back.
  // (Also on the very first render for a new photo, before its load has even started.)
  const stale = !activeDetail && !error && detail ? detail : null;
  const shown = activeDetail ?? stale;
  const shownTags = activeDetail
    ? activeTags
    : (stale?.tags ?? []).filter((t) => t.state === 'active');

  if (loading && !shown) {
    return (
      <div className="asset-inspector">
        <div className="view-loading" role="status">
          Loading asset details…
        </div>
      </div>
    );
  }

  if (!shown) {
    return (
      <div className="asset-inspector">
        <div className="error-banner" role="alert">
          {error ?? 'Asset details unavailable.'}
        </div>
        <button
          type="button"
          className="button"
          onClick={retryInitialDetail ?? (() => setAttempt((n) => n + 1))}
        >
          Retry details
        </button>
      </div>
    );
  }

  const { summary, photo_meta, video_meta, files, histogram } = shown;
  const primaryFile = files.find((f) => f.file_role === 'primary') ?? files[0];
  const cameraMake = photo_meta?.camera_make?.trim() ?? '';
  const cameraModel = (photo_meta?.camera_model ?? summary.camera_model)?.trim() ?? '';
  const cameraLabel =
    cameraMake && cameraModel && cameraModel.toLowerCase().startsWith(cameraMake.toLowerCase())
      ? cameraModel
      : [cameraMake, cameraModel].filter(Boolean).join(' ') || '—';
  const relSegments = primaryFile?.rel_path.split(/[\\/]/).filter(Boolean) ?? [];
  const folderLabel = relSegments.length > 1 ? relSegments.slice(0, -1).join(' / ') : null;
  const shutterLabel = formatShutterSpeed(photo_meta?.shutter_speed_sec ?? null);
  const locationLabel =
    [
      shown.overrides?.geo_city ?? photo_meta?.geo_city ?? video_meta?.geo_city ?? summary.geo_city,
      shown.overrides?.geo_country ??
        photo_meta?.geo_country ??
        video_meta?.geo_country ??
        summary.geo_country,
    ]
      .filter(Boolean)
      .join(', ') || '—';

  return (
    <div
      className={`asset-inspector${stale ? ' is-stale' : ''}`}
      aria-busy={stale ? true : undefined}
      inert={stale ? true : undefined}
    >
      {!stale && (
        <FaceReview
          key={shown.playback?.preview_url || assetId}
          assetId={assetId}
          admin={user?.role === 'admin'}
        />
      )}
      <div className="stack" style={{ gap: 6 }}>
        <div className="row" style={{ justifyContent: 'space-between', flexWrap: 'wrap' }}>
          <strong style={{ fontSize: 14, overflowWrap: 'anywhere' }}>
            {summary.title || primaryFile?.rel_path.split(/[\\/]/).pop() || summary.id}
          </strong>
          <Badge>{summary.kind}</Badge>
        </div>
        <div className="view-subtitle" style={{ marginTop: 0 }}>
          {formatDateTime(summary.capture_at_ms)}
        </div>
      </div>

      {histogram && (
        <div>
          <div className="workspace-label" style={{ marginBottom: 6 }}>
            RGB &amp; Luma Histogram
          </div>
          <HistogramChart histogram={histogram} />
        </div>
      )}

      <div>
        <div className="workspace-label" style={{ marginBottom: 6 }}>
          EXIF &amp; Media Info
        </div>
        <div className="exif-grid">
          <div>
            <div className="view-subtitle" style={{ marginTop: 0 }}>
              Camera
            </div>
            <div>{cameraLabel}</div>
          </div>
          <div>
            <div className="view-subtitle" style={{ marginTop: 0 }}>
              Lens
            </div>
            <div>{photo_meta?.lens_model || '—'}</div>
          </div>
          <div>
            <div className="view-subtitle" style={{ marginTop: 0 }}>
              Exposure
            </div>
            <div>
              {[
                photo_meta?.focal_length_mm ? `${Math.round(photo_meta.focal_length_mm)}mm` : null,
                photo_meta?.aperture_f ? `f/${photo_meta.aperture_f}` : null,
                shutterLabel,
                photo_meta?.iso ? `ISO ${photo_meta.iso}` : null,
              ]
                .filter(Boolean)
                .join(' · ') || '—'}
            </div>
          </div>
          <div>
            <div className="view-subtitle" style={{ marginTop: 0 }}>
              Dimensions
            </div>
            <div>
              {summary.width && summary.height ? `${summary.width} × ${summary.height}` : '—'}
            </div>
          </div>
          <div>
            <div className="view-subtitle" style={{ marginTop: 0 }}>
              Location
            </div>
            <div>{locationLabel}</div>
          </div>
          <div>
            <div className="view-subtitle" style={{ marginTop: 0 }}>
              Primary Size
            </div>
            <div>{primaryFile ? formatBytes(primaryFile.file_size) : '—'}</div>
          </div>
          {folderLabel && (
            <div style={{ gridColumn: '1 / -1' }}>
              <div className="view-subtitle" style={{ marginTop: 0 }}>
                Folder
              </div>
              <div style={{ overflowWrap: 'anywhere' }}>{folderLabel}</div>
            </div>
          )}
          {video_meta && (
            <>
              <div>
                <div className="view-subtitle" style={{ marginTop: 0 }}>
                  Video Codec
                </div>
                <div className="row" style={{ gap: 6 }}>
                  <span>{video_meta.video_codec || '—'}</span>
                  {video_meta.is_hdr && <Badge tone="info">HDR</Badge>}
                </div>
              </div>
              <div>
                <div className="view-subtitle" style={{ marginTop: 0 }}>
                  Duration / FPS
                </div>
                <div>
                  {[
                    formatDurationMs(video_meta.duration_ms),
                    video_meta.fps ? `${video_meta.fps.toFixed(2)} fps` : null,
                  ]
                    .filter(Boolean)
                    .join(' · ') || '—'}
                </div>
              </div>
            </>
          )}
        </div>
      </div>

      <form className="override-form" onSubmit={(e) => void handleSaveOverrides(e)}>
        <div className="row" style={{ justifyContent: 'space-between' }}>
          <div className="workspace-label">Metadata Overrides</div>
          {!canEdit && <Badge>Read-only</Badge>}
        </div>

        <label className="settings-field" style={{ marginBottom: 0 }}>
          <span className="view-subtitle" style={{ marginTop: 0 }}>
            Title
          </span>
          <input
            className="text-input"
            type="text"
            aria-label="Override title"
            placeholder="Optional title"
            value={title}
            disabled={!canEdit || savingOverrides}
            onChange={(e) => setTitle(e.target.value)}
          />
        </label>

        <label className="settings-field" style={{ marginBottom: 0 }}>
          <span className="view-subtitle" style={{ marginTop: 0 }}>
            Description
          </span>
          <textarea
            className="text-input"
            rows={2}
            aria-label="Override description"
            placeholder="Optional description"
            value={description}
            disabled={!canEdit || savingOverrides}
            onChange={(e) => setDescription(e.target.value)}
          />
        </label>

        <label className="settings-field" style={{ marginBottom: 0 }}>
          <span className="view-subtitle" style={{ marginTop: 0 }}>
            Capture Date
          </span>
          <input
            className="text-input"
            type="datetime-local"
            aria-label="Override capture date"
            value={captureInput}
            disabled={!canEdit || savingOverrides}
            onChange={(e) => setCaptureInput(e.target.value)}
          />
        </label>

        <div className="row" style={{ justifyContent: 'space-between' }}>
          <span className="view-subtitle" style={{ marginTop: 0 }}>
            Rating
          </span>
          <div className="star-rating-row" role="group" aria-label="Asset rating">
            {[1, 2, 3, 4, 5].map((starValue) => {
              const active = starValue <= rating;
              return (
                <button
                  key={starValue}
                  type="button"
                  className={active ? 'is-active' : undefined}
                  aria-label={`Rate ${starValue} star${starValue === 1 ? '' : 's'}`}
                  aria-pressed={active}
                  disabled={!canEdit || savingOverrides}
                  onClick={() => setRating((prev) => (prev === starValue ? 0 : starValue))}
                >
                  <Star size={15} fill={active ? 'currentColor' : 'none'} />
                </button>
              );
            })}
          </div>
        </div>

        <div className="row" style={{ gap: 8 }}>
          <input
            className="text-input"
            type="text"
            aria-label="Override city"
            placeholder="City"
            value={geoCity}
            disabled={!canEdit || savingOverrides}
            onChange={(e) => setGeoCity(e.target.value)}
          />
          <input
            className="text-input"
            type="text"
            aria-label="Override country"
            placeholder="Country"
            value={geoCountry}
            disabled={!canEdit || savingOverrides}
            onChange={(e) => setGeoCountry(e.target.value)}
          />
        </div>

        {canEdit && (
          <button type="submit" className="button button-primary" disabled={savingDetails}>
            {savingOverrides ? 'Saving…' : 'Save Overrides'}
          </button>
        )}
      </form>

      <div className="stack" style={{ gap: 8 }}>
        <div className="workspace-label">Tags ({shownTags.length})</div>
        <div className="tag-chip-list">
          {shownTags.length === 0 ? (
            <span className="view-subtitle" style={{ marginTop: 0 }}>
              No tags assigned.
            </span>
          ) : (
            shownTags.map((t) => (
              <span key={t.tag} className="tag-chip">
                <span>{t.tag}</span>
                {t.source === 'ai' && (
                  <span style={{ color: 'var(--text-muted)', fontSize: 10 }}>AI</span>
                )}
                {canEdit && (
                  <button
                    type="button"
                    aria-label={`Remove tag ${t.tag}`}
                    disabled={savingDetails}
                    onClick={() => void handleRemoveTag(t.tag)}
                  >
                    <X size={12} />
                  </button>
                )}
              </span>
            ))
          )}
        </div>

        {canEdit && (
          <form className="row" onSubmit={(e) => void handleAddTag(e)}>
            <input
              className="text-input"
              type="text"
              placeholder="Add tag…"
              aria-label="Add tag"
              value={tagInput}
              disabled={savingDetails}
              onChange={(e) => setTagInput(e.target.value)}
            />
            <button type="submit" className="button" disabled={savingDetails || !tagInput.trim()}>
              <Plus size={14} />
              Add
            </button>
          </form>
        )}
      </div>

      <div className="stack" style={{ gap: 6 }}>
        <div className="workspace-label">Stacked Files ({files.length})</div>
        {user?.role === 'admin' && files.some((f) => !f.is_missing) && (
          <div className="view-subtitle" style={{ marginTop: 0 }}>
            Edited a file while TruongPhoto was closed? Check just that file for changes.
          </div>
        )}
        {files.map((file) => (
          <div
            key={file.id}
            className="card"
            style={{
              padding: '8px 10px',
              background: 'var(--n-22, #222)',
              borderColor: 'var(--border-subtle)',
              minWidth: 0,
            }}
          >
            <div className="row" style={{ justifyContent: 'space-between', gap: 6 }}>
              <Badge>{file.file_role}</Badge>
              <span className="property-value">{formatBytes(file.file_size)}</span>
            </div>
            <div
              className="view-subtitle"
              style={{ marginTop: 4, fontSize: 12, overflowWrap: 'anywhere' }}
            >
              {file.rel_path}
            </div>
            {files.length > 1 && !file.is_missing && file.file_role !== 'motion_embedded' && (
              <a
                className="button file-download"
                download
                href={mediaOriginalUrl(summary.id, {
                  original: shown.playback.original_url,
                  fileRole: file.file_role,
                  download: true,
                })}
                aria-label={`Download ${file.rel_path}`}
              >
                <Download size={14} aria-hidden="true" />
                Download {file.extension.toUpperCase()}
              </a>
            )}
            {user?.role === 'admin' && !file.is_missing && (
              <button
                type="button"
                className="button refresh-original"
                aria-busy={checkingFile === file.id}
                aria-label={`Refresh from disk, ${file.rel_path}`}
                disabled={!!checkingFile || savingDetails}
                onClick={() => void refreshFromDisk(file)}
              >
                <RefreshCw
                  size={14}
                  aria-hidden="true"
                  className={checkingFile === file.id ? 'spin-icon' : undefined}
                />
                {checkingFile === file.id ? 'Checking original…' : 'Refresh from disk'}
              </button>
            )}
            {file.is_missing && (
              <div style={{ marginTop: 4 }}>
                <Badge tone="warn">Missing on disk</Badge>
              </div>
            )}
          </div>
        ))}
      </div>
    </div>
  );
};

// Memoized: the viewer re-renders every frame while a zoomed photo is dragged.
export const AssetInspector = React.memo(AssetInspectorView);
