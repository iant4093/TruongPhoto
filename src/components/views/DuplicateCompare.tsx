import { useEffect, useRef, useState } from 'react';
import { getAssetDetail, mediaPreviewUrl } from '../../lib/api';
import { formatBytes, formatDateTime } from '../../lib/format';
import type { AssetDetail, DuplicateGroup } from '../../types/api';

type Point = { x: number; y: number };
const center = { x: 0, y: 0 };
const clamp = (n: number, limit: number) => Math.min(limit, Math.max(-limit, n));

function Metadata({ id }: { id: string }) {
  const [detail, setDetail] = useState<AssetDetail>();
  const [error, setError] = useState(false);
  useEffect(() => {
    const controller = new AbortController();
    void getAssetDetail(id, controller.signal)
      .then((d) => {
        if (!controller.signal.aborted) setDetail(d);
      })
      .catch(() => {
        if (!controller.signal.aborted) setError(true);
      });
    return () => controller.abort();
  }, [id]);
  if (error) return <small>Details unavailable</small>;
  if (!detail) return <small>Reading details…</small>;
  const m = detail.photo_meta;
  const file = detail.files?.find((f) => f.file_role === 'primary') ?? detail.files?.[0];
  const info = [
    m?.camera_model,
    m?.lens_model,
    m?.focal_length_mm && `${m.focal_length_mm} mm`,
    m?.aperture_f && `ƒ/${m.aperture_f}`,
    m?.iso && `ISO ${m.iso}`,
    m?.shutter_speed_sec &&
      (m.shutter_speed_sec < 0.5
        ? `1/${Math.round(1 / m.shutter_speed_sec)} s`
        : `${m.shutter_speed_sec} s`),
  ].filter(Boolean);
  return (
    <>
      {file && (
        <span title={file.rel_path}>
          {file.rel_path} · {formatBytes(file.file_size)}
        </span>
      )}
      {info.length > 0 && <span>{info.join(' · ')}</span>}
    </>
  );
}

/** Only two previews are requested, even when a burst contains many photos. */
export function DuplicateCompare({ group, best }: { group: DuplicateGroup; best?: string }) {
  const first = Math.max(
    0,
    group.items.findIndex((a) => a.id === best),
  );
  const [pair, setPair] = useState([first, first === 0 ? 1 : 0]);
  const [zoom, setZoom] = useState(1);
  const [pan, setPan] = useState(center);
  const drag = useRef<{ x: number; y: number; from: Point; pointer: number } | null>(null);
  const limit = (zoom - 1) * 50;
  const reset = () => {
    setPan(center);
    setZoom(1);
  };
  const move = (x: number, y: number) => setPan({ x: clamp(x, limit), y: clamp(y, limit) });
  return (
    <section className="duplicate-compare" aria-label="Side by side comparison">
      <div className="compare-tools">
        <label>
          Linked zoom
          <input
            type="range"
            min="1"
            max="5"
            step="0.25"
            value={zoom}
            onChange={(e) => {
              setZoom(Number(e.target.value));
              setPan(center);
            }}
          />
          <output>{zoom}×</output>
        </label>
        <button className="button" type="button" disabled={zoom === 1} onClick={reset}>
          Fit both
        </button>
        <small>Drag or use the arrow keys to pan both previews.</small>
      </div>
      <div className="compare-pair">
        {pair.map((i, side) => {
          const photo = group.items[i];
          const focus = group.sharpness?.[i];
          return (
            <div key={side} className="compare-panel">
              <select
                aria-label={side ? 'Right photo' : 'Left photo'}
                className="text-input"
                value={i}
                onChange={(e) =>
                  setPair(pair.map((old, n) => (side === n ? Number(e.target.value) : old)))
                }
              >
                {group.items.map((item, n) => (
                  <option key={item.id} value={n} disabled={pair[1 - side] === n}>
                    {n + 1} · {item.title || formatDateTime(item.capture_at_ms)}
                    {item.id === best ? ' · Suggested' : ''}
                  </option>
                ))}
              </select>
              <div
                className="compare-photo"
                role="group"
                aria-label={`Photo ${i + 1} preview`}
                tabIndex={zoom > 1 ? 0 : -1}
                style={{
                  cursor: zoom > 1 ? 'grab' : 'default',
                  touchAction: zoom > 1 ? 'none' : 'pan-y',
                }}
                onDoubleClick={() => (zoom === 1 ? setZoom(2) : reset())}
                onKeyDown={(e) => {
                  if (zoom === 1 || !e.key.startsWith('Arrow')) return;
                  e.preventDefault();
                  e.stopPropagation();
                  move(
                    pan.x + (e.key === 'ArrowRight' ? -8 : e.key === 'ArrowLeft' ? 8 : 0),
                    pan.y + (e.key === 'ArrowDown' ? -8 : e.key === 'ArrowUp' ? 8 : 0),
                  );
                }}
                onPointerDown={(e) => {
                  if (zoom === 1 || !e.isPrimary) return;
                  e.currentTarget.setPointerCapture(e.pointerId);
                  drag.current = { from: pan, x: e.clientX, y: e.clientY, pointer: e.pointerId };
                }}
                onLostPointerCapture={() => {
                  drag.current = null;
                }}
                onPointerMove={(e) => {
                  const d = drag.current;
                  if (!d || d.pointer !== e.pointerId) return;
                  move(
                    d.from.x + (100 * (e.clientX - d.x)) / e.currentTarget.clientWidth,
                    d.from.y + (100 * (e.clientY - d.y)) / e.currentTarget.clientHeight,
                  );
                }}
              >
                <img
                  src={mediaPreviewUrl(photo.id)}
                  alt={photo.title || `Copy ${i + 1}`}
                  draggable={false}
                  decoding="async"
                  style={{ transform: `translate(${pan.x}%,${pan.y}%) scale(${zoom})` }}
                />
              </div>
              <strong>
                {photo.width && photo.height ? `${photo.width} × ${photo.height}` : 'Unknown size'}
                {focus != null ? ` · Sharpness ${focus.toFixed(2)}` : ''}
              </strong>
              <Metadata id={photo.id} key={photo.id} />
            </div>
          );
        })}
      </div>
    </section>
  );
}
