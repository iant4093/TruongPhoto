import React, { useEffect, useState } from 'react';
import { SlidersHorizontal, X } from 'lucide-react';
import { getPerson } from '../lib/api';
import { usePeoplePage } from './usePeoplePage';
import { notifyError } from '../store/feedback';
import { useAppStore } from '../store/useAppStore';
import type { AssetKind, PersonSummary, SearchMode, SearchRequest } from '../types/api';
import { Dropdown } from './Dropdown';
import { SegmentedControl } from './ui';

const SEARCH_MODES: ReadonlyArray<readonly [SearchMode, string]> = [
  ['hybrid', 'Hybrid'],
  ['semantic', 'Semantic'],
  ['ocr', 'OCR'],
  ['filters', 'Metadata'],
];

const KIND_OPTIONS: ReadonlyArray<readonly [AssetKind | '', string]> = [
  ['', 'All Media'],
  ['photo', 'Photo'],
  ['video', 'Video'],
  ['live_photo', 'Live Photo'],
  ['motion_photo', 'Motion Photo'],
  ['raw_jpg_stack', 'RAW + JPG'],
];

const ORIENTATION_OPTIONS: ReadonlyArray<readonly [string, string]> = [
  ['', 'Any orientation'],
  ['landscape', 'Landscape'],
  ['portrait', 'Portrait'],
  ['square', 'Square'],
];

function parsePositiveNum(raw: string): number | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  const n = Number(trimmed);
  return Number.isFinite(n) && n > 0 ? n : null;
}

function parsePositiveInt(raw: string): number | null {
  const n = parsePositiveNum(raw);
  return n !== null ? Math.round(n) : null;
}

const DAY_MS = 86_400_000;

/**
 * A stored filter date for a date box. Saved searches from before the boxes used local days
 * hold UTC midnight (start) or 23:59 UTC (end): those show their UTC date, or they would read
 * a day off.
 */
export function msToDateInput(ms: number | null | undefined, edge: 'start' | 'end'): string {
  if (ms == null || !Number.isFinite(ms)) return '';
  const d = new Date(ms);
  if (!Number.isFinite(d.getTime())) return '';
  const intoUtcDay = ((ms % DAY_MS) + DAY_MS) % DAY_MS;
  const savedAsUtc =
    edge === 'start'
      ? intoUtcDay === 0
      : intoUtcDay === DAY_MS - 1 || intoUtcDay === DAY_MS - 1000 || intoUtcDay === DAY_MS - 60_000;
  if (savedAsUtc) return d.toISOString().slice(0, 10);
  // The date boxes are in local days, like the photo dates in the timeline.
  const year = d.getFullYear();
  const month = String(d.getMonth() + 1).padStart(2, '0');
  const day = String(d.getDate()).padStart(2, '0');
  return `${year}-${month}-${day}`;
}

function parseDateStartMs(value: string): number | null {
  if (!value) return null;
  // No "Z": local midnight, so a photo taken late in the evening is in its own day.
  const parsed = new Date(`${value}T00:00:00`).getTime();
  return Number.isFinite(parsed) ? parsed : null;
}

function parseDateEndMs(value: string): number | null {
  if (!value) return null;
  const parsed = new Date(`${value}T23:59:59.999`).getTime();
  return Number.isFinite(parsed) ? parsed : null;
}

function parseTagsInput(raw: string): string[] | null {
  const tags = raw
    .split(',')
    .map((t) => t.trim())
    .filter(Boolean);
  return tags.length > 0 ? tags : null;
}

// Ask AI and smart albums can set constraints with no corresponding field.
// The relationship belongs to the people filter, not a separate chip.
type FilterKey = Exclude<
  keyof SearchRequest,
  'mode' | 'query' | 'cursor' | 'limit' | 'offset' | 'match_any_person'
>;
const filterNames: Record<FilterKey, string> = {
  folder_id: 'Folder',
  ocr_query: 'Image text',
  kind: 'Type',
  exclude_kind: 'Exclude',
  favorite: 'Favorites',
  date_from_ms: 'From',
  date_to_ms: 'Through',
  geo_query: 'Place',
  exclude_geo_query: 'Outside',
  person_ids: 'People',
  exclude_person_ids: 'Exclude people',
  has_people: 'Faces',
  min_faces: 'Min faces',
  max_faces: 'Max faces',
  tags: 'Tags',
  camera_model: 'Camera',
  lens_model: 'Lens',
  orientation: 'Orientation',
  focal_length_min_mm: 'Min mm',
  focal_length_max_mm: 'Max mm',
  aperture_min_f: 'Min f/',
  aperture_max_f: 'Max f/',
  iso_min: 'Min ISO',
  iso_max: 'Max ISO',
  shutter_speed_min_sec: 'Min seconds',
  shutter_speed_max_sec: 'Max seconds',
  sort_by: 'Sort',
};
const filterKeys = Object.keys(filterNames) as FilterKey[];

function describeFilter(key: FilterKey, request: SearchRequest, folder?: string, person?: string) {
  const value = request[key];
  if (value == null || value === '' || (Array.isArray(value) && !value.length)) return null;
  if (key === 'favorite') return value ? 'Favorites only' : 'Not favorited';
  if (key === 'has_people') return value ? 'With faces' : 'Without faces';
  let label: string;
  if (key === 'folder_id') label = folder ?? 'Selected folder';
  else if (key === 'person_ids' || key === 'exclude_person_ids') {
    const count = request[key]!.length;
    if (key === 'person_ids' && count > 1) {
      label = request.match_any_person ? `Any of ${count}` : `All ${count}`;
    } else label = key === 'person_ids' && person ? person : String(count);
  } else if (key === 'date_from_ms' || key === 'date_to_ms') {
    label = msToDateInput(request[key], key === 'date_from_ms' ? 'start' : 'end');
  } else if (key === 'kind' || key === 'exclude_kind') {
    label = KIND_OPTIONS.find(([kind]) => kind === value)?.[1] ?? String(value);
  } else
    label = Array.isArray(value)
      ? value.join(', ')
      : key === 'sort_by'
        ? String(value).replaceAll('_', ' ')
        : String(value);
  return `${filterNames[key]} · ${label}`;
}

export const SearchFilterBar: React.FC = () => {
  const searchRequest = useAppStore((s) => s.searchRequest);
  const searchLoading = useAppStore((s) => s.searchLoading);
  const runSearch = useAppStore((s) => s.runSearch);
  const clearSearch = useAppStore((s) => s.clearSearch);

  const folderName = useAppStore((s) =>
    searchRequest.folder_id
      ? s.folders.find((folder) => folder.id === searchRequest.folder_id)?.name
      : undefined,
  );
  // Don't fetch a directory of people for a simple text search.
  const [expanded, setExpanded] = useState(false);
  const toggle = React.useRef<HTMLButtonElement>(null);
  const [personQuery, setPersonQuery] = useState('');
  const picker = usePeoplePage(expanded, personQuery);
  const selectedId = searchRequest.person_ids?.[0];
  const [selected, setSelected] = useState<PersonSummary>();
  const people = picker.people ?? [];
  const needSelected = !!selectedId && !!picker.people && !people.some((p) => p.id === selectedId);

  const [cameraInput, setCameraInput] = useState(searchRequest.camera_model ?? '');
  const [lensInput, setLensInput] = useState(searchRequest.lens_model ?? '');
  const [focalMinInput, setFocalMinInput] = useState(
    searchRequest.focal_length_min_mm != null ? String(searchRequest.focal_length_min_mm) : '',
  );
  const [focalMaxInput, setFocalMaxInput] = useState(
    searchRequest.focal_length_max_mm != null ? String(searchRequest.focal_length_max_mm) : '',
  );
  const [apertureMaxInput, setApertureMaxInput] = useState(
    searchRequest.aperture_max_f != null ? String(searchRequest.aperture_max_f) : '',
  );
  const [isoMinInput, setIsoMinInput] = useState(
    searchRequest.iso_min != null ? String(searchRequest.iso_min) : '',
  );
  const [geoInput, setGeoInput] = useState(searchRequest.geo_query ?? '');
  const [tagInput, setTagInput] = useState((searchRequest.tags ?? []).join(', '));
  const [dateFromInput, setDateFromInput] = useState(() =>
    msToDateInput(searchRequest.date_from_ms, 'start'),
  );
  const [dateToInput, setDateToInput] = useState(() =>
    msToDateInput(searchRequest.date_to_ms, 'end'),
  );

  useEffect(() => {
    setCameraInput(searchRequest.camera_model ?? '');
    setLensInput(searchRequest.lens_model ?? '');
    setFocalMinInput(
      searchRequest.focal_length_min_mm != null ? String(searchRequest.focal_length_min_mm) : '',
    );
    setFocalMaxInput(
      searchRequest.focal_length_max_mm != null ? String(searchRequest.focal_length_max_mm) : '',
    );
    setApertureMaxInput(
      searchRequest.aperture_max_f != null ? String(searchRequest.aperture_max_f) : '',
    );
    setIsoMinInput(searchRequest.iso_min != null ? String(searchRequest.iso_min) : '');
    setGeoInput(searchRequest.geo_query ?? '');
    setTagInput((searchRequest.tags ?? []).join(', '));
    setDateFromInput(msToDateInput(searchRequest.date_from_ms, 'start'));
    setDateToInput(msToDateInput(searchRequest.date_to_ms, 'end'));
  }, [
    searchRequest.camera_model,
    searchRequest.lens_model,
    searchRequest.focal_length_min_mm,
    searchRequest.focal_length_max_mm,
    searchRequest.aperture_max_f,
    searchRequest.iso_min,
    searchRequest.geo_query,
    searchRequest.tags,
    searchRequest.date_from_ms,
    searchRequest.date_to_ms,
  ]);

  useEffect(() => {
    if (!selectedId || !needSelected) return;
    const controller = new AbortController();
    void getPerson(selectedId, controller.signal)
      .then((p) => {
        if (!controller.signal.aborted) setSelected(p);
      })
      .catch(() => {
        if (!controller.signal.aborted) setSelected(undefined);
      });
    return () => controller.abort();
  }, [needSelected, selectedId]);

  const personName =
    people.find((p) => p.id === selectedId)?.name ??
    (selected?.id === selectedId ? selected?.name : null);
  const activeFilters = filterKeys.flatMap((key) => {
    const name = describeFilter(key, searchRequest, folderName, personName ?? undefined);
    return name ? [{ key, name }] : [];
  });
  const removeFilters = (keys: FilterKey[]) => {
    const patch = Object.fromEntries(keys.map((key) => [key, null]));
    void runSearch(
      {
        ...patch,
        ...(keys.includes('person_ids') && { match_any_person: false }),
        query: searchRequest.query ?? '',
        offset: 0,
      },
      { keepInput: true },
    ).catch((err) => notifyError(err, 'Search failed'));
    toggle.current?.focus({ preventScroll: true });
  };

  const executeSearch = (patch: Partial<SearchRequest>) => {
    void runSearch(
      {
        query: searchRequest.query ?? '',
        camera_model: cameraInput.trim() || null,
        lens_model: lensInput.trim() || null,
        focal_length_min_mm: parsePositiveNum(focalMinInput),
        focal_length_max_mm: parsePositiveNum(focalMaxInput),
        aperture_max_f: parsePositiveNum(apertureMaxInput),
        iso_min: parsePositiveInt(isoMinInput),
        geo_query: geoInput.trim() || null,
        tags: parseTagsInput(tagInput),
        // Preserve the exact edges of a saved UTC range or a time-specific
        // query from Ask AI on unrelated filter changes.
        ...(dateFromInput !== msToDateInput(searchRequest.date_from_ms, 'start') && {
          date_from_ms: parseDateStartMs(dateFromInput),
        }),
        ...(dateToInput !== msToDateInput(searchRequest.date_to_ms, 'end') && {
          date_to_ms: parseDateEndMs(dateToInput),
        }),
        offset: 0,
        ...patch,
      },
      { keepInput: true },
    ).catch((err) => notifyError(err, 'Search failed'));
  };

  const handleSubmit = (event: React.FormEvent) => {
    event.preventDefault();
    executeSearch({});
    setExpanded(false);
    toggle.current?.focus();
  };

  return (
    <form className="search-filter-bar" onSubmit={handleSubmit} aria-label="Search filters">
      <div className="search-filter-toolbar">
        <SegmentedControl
          value={searchRequest.mode ?? 'hybrid'}
          options={SEARCH_MODES}
          onChange={(mode) => executeSearch({ mode })}
        />
        <button
          ref={toggle}
          type="button"
          className="button"
          aria-expanded={expanded}
          onClick={() => setExpanded((prev) => !prev)}
        >
          <SlidersHorizontal size={14} />
          <span>{expanded ? 'Hide filters' : 'Filters'}</span>
        </button>
        <button
          type="button"
          className="button button-quiet clear-search-action"
          onClick={clearSearch}
        >
          <X size={13} />
          <span>Clear Search</span>
        </button>
      </div>
      {activeFilters.length > 0 && (
        <div className="search-active-filters" role="group" aria-label="Applied filters">
          {activeFilters.map(({ key, name }) => (
            <button
              key={key}
              type="button"
              className="button"
              title={name}
              aria-label={`Remove ${name}`}
              onClick={() => removeFilters([key])}
            >
              <span>{name}</span>
              <X size={13} />
            </button>
          ))}
          {activeFilters.length > 1 && (
            <button
              type="button"
              className="button button-quiet"
              onClick={() => removeFilters(activeFilters.map(({ key }) => key))}
            >
              Clear filters
            </button>
          )}
        </div>
      )}

      {expanded && (
        <div className="search-filter-grid">
          <div className="settings-field" style={{ marginBottom: 0 }}>
            <span className="workspace-label">Media Kind</span>
            <Dropdown
              label="Media Kind"
              value={searchRequest.kind ?? ''}
              options={KIND_OPTIONS}
              onChange={(val) => executeSearch({ kind: (val as AssetKind | '') || null })}
            />
          </div>

          <label className="settings-field" style={{ marginBottom: 0 }}>
            <span className="workspace-label">Camera</span>
            <input
              aria-label="Camera"
              className="text-input"
              type="text"
              placeholder="e.g. Canon R7, iPhone"
              value={cameraInput}
              onChange={(e) => setCameraInput(e.target.value)}
            />
          </label>

          <label className="settings-field" style={{ marginBottom: 0 }}>
            <span className="workspace-label">Lens</span>
            <input
              aria-label="Lens"
              className="text-input"
              type="text"
              placeholder="e.g. 17-40, 56mm, 100-400"
              value={lensInput}
              onChange={(e) => setLensInput(e.target.value)}
            />
          </label>

          <div className="settings-field" style={{ marginBottom: 0 }}>
            <span className="workspace-label">Orientation</span>
            <Dropdown
              label="Orientation"
              value={searchRequest.orientation ?? ''}
              options={ORIENTATION_OPTIONS}
              onChange={(val) => executeSearch({ orientation: val || null })}
            />
          </div>

          <label className="settings-field" style={{ marginBottom: 0 }}>
            <span className="workspace-label">Focal Min / Max (mm)</span>
            <div className="row" style={{ gap: 6 }}>
              <input
                aria-label="Focal min mm"
                className="text-input"
                type="number"
                min={1}
                step="any"
                placeholder="Min"
                style={{ width: '100%' }}
                value={focalMinInput}
                onChange={(e) => setFocalMinInput(e.target.value)}
              />
              <input
                aria-label="Focal max mm"
                className="text-input"
                type="number"
                min={1}
                step="any"
                placeholder="Max"
                style={{ width: '100%' }}
                value={focalMaxInput}
                onChange={(e) => setFocalMaxInput(e.target.value)}
              />
            </div>
          </label>

          <label className="settings-field" style={{ marginBottom: 0 }}>
            <span className="workspace-label">Max Aperture (f/)</span>
            <input
              aria-label="Max Aperture"
              className="text-input"
              type="number"
              min={0.7}
              step="0.1"
              placeholder="e.g. 1.8"
              style={{ width: '100%' }}
              value={apertureMaxInput}
              onChange={(e) => setApertureMaxInput(e.target.value)}
            />
          </label>

          <label className="settings-field" style={{ marginBottom: 0 }}>
            <span className="workspace-label">Min ISO</span>
            <input
              aria-label="Min ISO"
              className="text-input"
              type="number"
              min={25}
              step={100}
              placeholder="e.g. 1600"
              style={{ width: '100%' }}
              value={isoMinInput}
              onChange={(e) => setIsoMinInput(e.target.value)}
            />
          </label>

          <label className="settings-field" style={{ marginBottom: 0 }}>
            <span className="workspace-label">Location / Geo</span>
            <input
              aria-label="Location / Geo"
              className="text-input"
              type="text"
              placeholder="City or country"
              value={geoInput}
              onChange={(e) => setGeoInput(e.target.value)}
            />
          </label>

          <label className="settings-field" style={{ marginBottom: 0 }}>
            <span className="workspace-label">Tag</span>
            <input
              aria-label="Tag"
              className="text-input"
              type="text"
              placeholder="e.g. sunset, receipt"
              value={tagInput}
              onChange={(e) => setTagInput(e.target.value)}
            />
          </label>

          <div className="settings-field" style={{ marginBottom: 0 }}>
            <span className="workspace-label">Person</span>
            {(personQuery || picker.more) && (
              <input
                type="search"
                aria-label="Find a person"
                className="text-input"
                placeholder="Find a person"
                value={personQuery}
                onChange={(e) => setPersonQuery(e.currentTarget.value)}
              />
            )}
            {picker.failed && (
              <button type="button" className="button" onClick={picker.retry}>
                Retry people
              </button>
            )}
            <Dropdown
              label="Person"
              value={searchRequest.person_ids?.[0] ?? ''}
              options={[
                ['', 'Any person'] as const,
                ...(needSelected && selected && selected.id === selectedId ? [selected] : [])
                  .concat(people)
                  .map((person) => [person.id, person.name || 'Unnamed'] as const),
              ]}
              onChange={(val) => {
                setSelected(people.find((person) => person.id === val));
                executeSearch({
                  person_ids: val ? [val] : null,
                  match_any_person: false,
                });
              }}
            />
            {picker.more && (
              <button
                type="button"
                className="button"
                disabled={picker.busy}
                onClick={picker.loadMore}
              >
                More people
              </button>
            )}
          </div>

          <label className="settings-field" style={{ marginBottom: 0 }}>
            <span className="workspace-label">Date From</span>
            <input
              aria-label="Date From"
              className="text-input"
              type="date"
              value={dateFromInput}
              onChange={(e) => {
                const next = e.target.value;
                setDateFromInput(next);
                executeSearch({ date_from_ms: parseDateStartMs(next) });
              }}
            />
          </label>

          <label className="settings-field" style={{ marginBottom: 0 }}>
            <span className="workspace-label">Date To</span>
            <input
              aria-label="Date To"
              className="text-input"
              type="date"
              value={dateToInput}
              onChange={(e) => {
                const next = e.target.value;
                setDateToInput(next);
                executeSearch({ date_to_ms: parseDateEndMs(next) });
              }}
            />
          </label>

          <label
            className="row"
            style={{
              minHeight: 34,
              cursor: 'pointer',
              fontSize: 12,
              padding: '0 4px',
            }}
          >
            <input
              type="checkbox"
              aria-label="Favorites only"
              checked={Boolean(searchRequest.favorite)}
              onChange={(e) => executeSearch({ favorite: e.target.checked ? true : null })}
            />
            <span>Favorites only</span>
          </label>
        </div>
      )}
      {expanded && (
        <button
          type="submit"
          className="button button-primary apply-search-filters"
          disabled={searchLoading}
        >
          Apply filters
        </button>
      )}
    </form>
  );
};
