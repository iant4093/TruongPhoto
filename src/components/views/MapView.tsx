import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  LngLatBounds,
  Map as MapLibreMap,
  Marker,
  addProtocol,
  setWorkerUrl,
  type GeoJSONSourceSpecification,
  type MapMovementEvent,
  type StyleSpecification,
} from 'maplibre-gl';
import maplibreWorkerUrl from 'maplibre-gl/dist/maplibre-gl-worker.mjs?url';
import 'maplibre-gl/dist/maplibre-gl.css';
import { Protocol } from 'pmtiles';
import { ChevronLeft, ChevronRight, Globe, MapPin, Maximize2, X } from 'lucide-react';
import { getMapClusters, getMapConfig, getMapPoints, mediaThumbUrl } from '../../lib/api';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';
import { formatDateTime, plural } from '../../lib/format';
import { WORLD_GRATICULE_GEOJSON, WORLD_LAND_GEOJSON } from '../../lib/worldGeoJson';
import { errorMessage, useAppStore } from '../../store/useAppStore';
import type { MapCluster, MapConfigResponse, MapPointsResponse } from '../../types/api';
import { Badge, EmptyState } from '../ui';

const INITIAL_BBOX = {
  min_lat: -85,
  max_lat: 85,
  min_lng: -180,
  max_lng: 180,
  zoom: 2,
};

let pmtilesProtocolRegistered = false;

// Avoid allocating a second GPU context to probe the first. The renderer
// still has to request WebGL 2, which may fail on a busy or blocked GPU.
export function hasWebGLSupport(): boolean {
  return typeof WebGL2RenderingContext !== 'undefined';
}

function ensurePmtilesProtocol(): void {
  if (pmtilesProtocolRegistered) return;
  if (typeof maplibreWorkerUrl === 'string' && maplibreWorkerUrl.length > 0) {
    setWorkerUrl(maplibreWorkerUrl);
  }
  const protocol = new Protocol();
  addProtocol('pmtiles', protocol.tile);
  pmtilesProtocolRegistered = true;
}

function resolvePmtilesSourceUrl(pmtilesPath: string): string {
  if (/^https?:\/\//i.test(pmtilesPath)) {
    return `pmtiles://${pmtilesPath}`;
  }
  const origin = typeof window !== 'undefined' ? window.location.origin : '';
  return `pmtiles://${origin}${pmtilesPath}`;
}

// Fit to the detail we can show offline. Keep pinch, wheel and keyboard
// zoom available for separating neighboring photos or inspecting exact pins.
export function mapAutoZoomLimit(
  config: Pick<MapConfigResponse, 'tile_mode' | 'pmtiles_url'>,
): number | null {
  if (config.tile_mode === 'online_openfreemap') return null;
  if (!config.pmtiles_url) return 4;
  return /(?:^|\/)world-z0-z6\.pmtiles(?:[?#]|$)/.test(config.pmtiles_url) ? 6 : null;
}

export function clusterZoom(zoom: number, cluster: MapCluster, limit: number | null): number {
  // A group spread over several locations can split as the user explores it.
  // At a single location extra zoom would only enlarge the same map tile.
  const spread = cluster.min_lat !== cluster.max_lat || cluster.min_lon !== cluster.max_lon;
  const target = Math.min(spread ? 14 : (limit ?? 14), Math.max(Math.floor(zoom) + 2, 6));
  return Math.max(zoom, target);
}

export function buildMapStyle(config: MapConfigResponse): StyleSpecification | string {
  if (config.tile_mode === 'online_openfreemap') {
    return config.online_style_url;
  }

  if (config.pmtiles_url) {
    return {
      version: 8,
      sources: {
        protomaps: {
          type: 'vector',
          url: resolvePmtilesSourceUrl(config.pmtiles_url),
        },
      },
      layers: [
        {
          id: 'background',
          type: 'background',
          paint: { 'background-color': '#122b3c' },
        },
        {
          id: 'earth',
          type: 'fill',
          source: 'protomaps',
          'source-layer': 'earth',
          paint: { 'fill-color': '#395047' },
        },
        {
          id: 'water',
          type: 'fill',
          source: 'protomaps',
          'source-layer': 'water',
          paint: { 'fill-color': '#122b3c' },
        },
        {
          id: 'boundaries',
          type: 'line',
          source: 'protomaps',
          'source-layer': 'boundaries',
          paint: { 'line-color': '#99ada2', 'line-width': 1 },
        },
        {
          id: 'roads',
          type: 'line',
          source: 'protomaps',
          'source-layer': 'roads',
          paint: { 'line-color': '#697e72', 'line-width': 0.8 },
        },
        {
          id: 'buildings',
          type: 'fill',
          source: 'protomaps',
          'source-layer': 'buildings',
          paint: { 'fill-color': '#50615a' },
        },
        // Use the names in the offline archive and the device's fonts. No
        // extra font, tile or geocoding server is needed for place labels.
        {
          id: 'place-dots',
          type: 'circle',
          source: 'protomaps',
          'source-layer': 'places',
          minzoom: 4,
          filter: ['==', ['get', 'kind'], 'locality'],
          paint: { 'circle-radius': 2, 'circle-color': '#d5ded4' },
        },
        {
          id: 'place-labels',
          type: 'symbol',
          source: 'protomaps',
          'source-layer': 'places',
          minzoom: 1,
          layout: {
            'symbol-sort-key': ['number', ['get', 'min_zoom'], 8],
            'text-field': ['coalesce', ['get', 'name:en'], ['get', 'name']],
            'text-font': ['system-ui', 'sans-serif'],
            'text-size': ['match', ['get', 'kind'], 'country', 15, 'region', 13, 12],
            'text-anchor': 'top',
            'text-offset': [
              'case',
              ['!=', ['get', 'kind'], 'locality'],
              ['literal', [0, 0]],
              ['<=', ['number', ['get', 'min_zoom'], 8], 4],
              ['literal', [0, 2]],
              ['literal', [0, 0.5]],
            ],
            'text-padding': 6,
          },
          paint: {
            'text-color': '#f1f5ee',
            'text-halo-color': '#192f31',
            'text-halo-width': 1.5,
          },
        },
      ],
    };
  }

  return {
    version: 8,
    sources: {
      'world-land': {
        type: 'geojson',
        data: WORLD_LAND_GEOJSON as unknown as GeoJSONSourceSpecification['data'],
      },
      'world-graticule': {
        type: 'geojson',
        data: WORLD_GRATICULE_GEOJSON as unknown as GeoJSONSourceSpecification['data'],
      },
    },
    layers: [
      {
        id: 'ocean-bg',
        type: 'background',
        paint: { 'background-color': '#122b3c' },
      },
      {
        id: 'graticule-lines',
        type: 'line',
        source: 'world-graticule',
        paint: { 'line-color': '#274457', 'line-width': 0.75 },
      },
      {
        id: 'land-fill',
        type: 'fill',
        source: 'world-land',
        paint: { 'fill-color': '#395047' },
      },
      {
        id: 'land-coastline',
        type: 'line',
        source: 'world-land',
        paint: { 'line-color': '#99ada2', 'line-width': 1 },
      },
    ],
  };
}

function clusterDisplayLabel(cluster: MapCluster): string {
  if (cluster.label && cluster.label.trim()) {
    return cluster.label;
  }
  return `${cluster.lat.toFixed(2)}, ${cluster.lon.toFixed(2)}`;
}

/**
 * The longitude range in view, wrapped into -180..180. A view across the dateline (west > east
 * after wrapping) is sent as such, so photos on both sides show; a view of the whole world or
 * more asks for everything.
 */
function lngRange(west: number, east: number): { min_lng: number; max_lng: number } {
  if (east - west >= 360) return { min_lng: -180, max_lng: 180 };
  const min = ((((west + 180) % 360) + 360) % 360) - 180;
  const max = min + (east - west);
  return { min_lng: min, max_lng: max <= 180 ? max : max - 360 };
}

// Leave the largest empty longitude gap outside the frame. A library
// straddling the date line should not open on the other side of the world.
export function libraryBounds(clusters: readonly MapCluster[]): LngLatBounds | null {
  if (!clusters.length) return null;
  const ordered = [...clusters].sort((a, b) => a.min_lon - b.min_lon);
  const extent = new LngLatBounds();
  for (const c of ordered) {
    extent.extend([c.min_lon, c.min_lat]);
    extent.extend([c.max_lon, c.max_lat]);
  }
  let west = extent.getWest();
  let east = extent.getEast();
  let gap = west + 360 - east;
  let covered = west;
  for (const c of ordered) {
    if (c.min_lon - covered > gap) {
      gap = c.min_lon - covered;
      west = c.min_lon;
      east = covered + 360;
    }
    covered = Math.max(covered, c.max_lon);
  }
  return new LngLatBounds([west, extent.getSouth()], [east, extent.getNorth()]);
}

function fitLibrary(
  map: MapLibreMap,
  clusters: MapCluster[],
  animate: boolean,
  zoomLimit: number | null,
) {
  const bounds = libraryBounds(clusters);
  if (!bounds) {
    map.flyTo({ center: [0, 20], zoom: 2, animate });
    return;
  }
  const { clientWidth, clientHeight } = map.getContainer();
  const padding = Math.min(64, clientWidth / 5, clientHeight / 5);
  map.fitBounds(bounds, { padding, maxZoom: zoomLimit ?? 12, animate });
}

interface StripAnchor {
  cursor: string;
  start: number;
  total: number;
}

interface StripPage extends MapPointsResponse {
  history: StripAnchor[];
}

// The latest controller can change between setup and cleanup as the user
// moves the map, retries, or pages. Cancel whichever request is active now.
function cancelRequest(ref: React.RefObject<AbortController | null>) {
  ref.current?.abort();
  ref.current = null;
}

function replaceRequest(ref: React.RefObject<AbortController | null>) {
  cancelRequest(ref);
  const controller = new AbortController();
  ref.current = controller;
  return controller.signal;
}

export const MapView: React.FC = () => {
  const openLightbox = useAppStore((s) => s.openLightbox);
  const libraryRevision = useAppStore((s) => s.libraryRevision);

  const [webglAvailable, setWebglAvailable] = useState(hasWebGLSupport);

  const [config, setConfig] = useState<MapConfigResponse | null>(null);
  const [clusters, setClusters] = useState<MapCluster[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  const [selectedCluster, setSelectedCluster] = useState<MapCluster | null>(null);
  // Retain just one page of photo metadata and a cursor for each previous page.
  const [strip, setStrip] = useState<StripPage | null>(null);
  const [loadingStrip, setLoadingStrip] = useState(false);
  const [failedPage, setFailedPage] = useState<StripAnchor[] | null>(null);
  const stripStart = strip?.history.at(-1)?.start ?? 0;
  const listRef = useRef<HTMLDivElement | null>(null);
  const pointsRequest = useRef<AbortController | null>(null);
  const clustersRequest = useRef<AbortController | null>(null);
  const configRequest = useRef<AbortController | null>(null);

  const mapContainerRef = useRef<HTMLDivElement | null>(null);
  const mapInstanceRef = useRef<MapLibreMap | null>(null);
  const autoZoomLimit = useRef<number | null>(null);
  const awaitingInitialFit = useRef(true);
  const [mapInstanceVersion, setMapInstanceVersion] = useState(0);
  const markersByIdRef = useRef<
    Map<
      string,
      {
        marker: Marker;
        el: HTMLButtonElement;
        img: HTMLImageElement;
        badge: HTMLSpanElement;
        cluster: MapCluster;
      }
    >
  >(new Map());
  const fitButton = useRef<HTMLButtonElement>(null);
  const closeButton = useRef<HTMLButtonElement>(null);
  const originButton = useRef<{ button: HTMLButtonElement; cover: string } | null>(null);
  const selectClusterRef = useRef<(c: MapCluster, button: HTMLButtonElement) => void>(() => {});
  const loadClusters = useCallback(async (fitAll = false) => {
    const map = mapInstanceRef.current;
    const signal = replaceRequest(clustersRequest);
    const bounds = !fitAll && map && !awaitingInitialFit.current ? map.getBounds() : null;
    const area =
      bounds && map
        ? {
            min_lat: Math.max(-85, bounds.getSouth()),
            max_lat: Math.min(85, bounds.getNorth()),
            ...lngRange(bounds.getWest(), bounds.getEast()),
            zoom: Math.max(0, Math.min(20, Math.round(map.getZoom()))),
          }
        : INITIAL_BBOX;
    try {
      const response = await getMapClusters(area, signal);
      if (signal.aborted) return;
      setClusters(response.clusters);
      setError(null);
      if (fitAll && map && map === mapInstanceRef.current) {
        awaitingInitialFit.current = false;
        fitLibrary(map, response.clusters, true, autoZoomLimit.current);
      }
    } catch (err) {
      if (!signal.aborted) setError(errorMessage(err));
    }
  }, []);

  const loadInitialMap = useCallback(async () => {
    const signal = replaceRequest(configRequest);
    setLoading(true);
    setError(null);
    try {
      const cfg = await getMapConfig(signal);
      if (signal.aborted) return;
      setConfig(cfg);
      await loadClusters();
    } catch (err) {
      if (!signal.aborted) setError(errorMessage(err));
    } finally {
      if (!signal.aborted) setLoading(false);
    }
  }, [loadClusters]);

  useEffect(() => {
    void loadInitialMap();
    return () => {
      cancelRequest(configRequest);
      cancelRequest(clustersRequest);
      cancelRequest(pointsRequest);
    };
  }, [loadInitialMap, libraryRevision]);

  const closeStrip = useCallback((restoreFocus = true) => {
    const origin = originButton.current;
    originButton.current = null;
    if (restoreFocus && origin) {
      // Zooming can replace the original button with a new marker for
      // the same photo. Fit All is a stable fallback after a pan.
      const replacement = origin.button.isConnected
        ? origin.button
        : Array.from(markersByIdRef.current.values()).find(
            (m) => m.cluster.cover_asset_id === origin.cover,
          )?.el;
      (replacement ?? fitButton.current)?.focus({ preventScroll: true });
    }
    cancelRequest(pointsRequest);
    setSelectedCluster(null);
    setStrip(null);
    setFailedPage(null);
    setLoadingStrip(false);
  }, []);

  const loadStrip = useCallback(async (cluster: MapCluster, history: StripAnchor[]) => {
    const signal = replaceRequest(pointsRequest);
    setLoadingStrip(true);
    setFailedPage(null);
    const fetchPage = (cursor?: string) =>
      getMapPoints(
        {
          min_lat: cluster.min_lat,
          max_lat: cluster.max_lat,
          min_lng: cluster.min_lon,
          max_lng: cluster.max_lon,
          limit: 100,
          cursor,
        },
        signal,
      );
    try {
      const page = await fetchPage(history.at(-1)?.cursor);
      if (signal.aborted) return;
      // A scan or deletion can move the page boundary. Return to the
      // first page rather than showing an out-of-range position.
      if (history.length && (!page.items.length || page.total_count !== history.at(-1)?.total)) {
        const first = page.total_count ? await fetchPage() : page;
        if (!signal.aborted) setStrip({ ...first, history: [] });
      } else {
        setStrip({ ...page, history });
      }
    } catch {
      if (!signal.aborted) setFailedPage(history);
    } finally {
      if (!signal.aborted) setLoadingStrip(false);
    }
  }, []);

  const prevLibraryRevisionRef = useRef(libraryRevision);
  useEffect(() => {
    if (libraryRevision === prevLibraryRevisionRef.current) return;
    prevLibraryRevisionRef.current = libraryRevision;
    if (selectedCluster) void loadStrip(selectedCluster, strip?.history ?? []);
  }, [libraryRevision, selectedCluster, strip, loadStrip]);

  const handleSelectCluster = useCallback(
    (cluster: MapCluster, button: HTMLButtonElement) => {
      originButton.current = { button, cover: cluster.cover_asset_id };
      setSelectedCluster(cluster);
      setStrip(null);
      void loadStrip(cluster, []);
      const map = mapInstanceRef.current;
      if (map && map.getZoom() < 14) {
        map.flyTo({
          center: [cluster.lon, cluster.lat],
          zoom: clusterZoom(map.getZoom(), cluster, autoZoomLimit.current),
        });
      }
    },
    [loadStrip],
  );

  const handleFitAll = useCallback(() => {
    closeStrip(false);
    if (listRef.current) listRef.current.scrollTop = 0;
    if (mapInstanceRef.current) void loadClusters(true);
  }, [closeStrip, loadClusters]);

  const mapTileMode = config?.tile_mode ?? null;
  const mapPmtilesUrl = config?.pmtiles_url ?? null;
  const mapOnlineStyleUrl = config?.online_style_url ?? null;

  // Initialize MapLibre GL JS only when WebGL is supported or map style source actually changes
  useEffect(() => {
    if (!webglAvailable || !mapTileMode || !mapOnlineStyleUrl || !mapContainerRef.current) return;

    const styleConfig: MapConfigResponse = {
      tile_mode: mapTileMode,
      available_pmtiles: [],
      pmtiles_url: mapPmtilesUrl,
      online_style_url: mapOnlineStyleUrl,
      total_geotagged: 0,
    };

    let map: MapLibreMap;
    try {
      ensurePmtilesProtocol();
      map = new MapLibreMap({
        container: mapContainerRef.current,
        style: buildMapStyle(styleConfig),
        center: [0, 20],
        zoom: 2,
        // OpenStreetMap data (offline Protomaps basemap and online OpenFreeMap) must be credited.
        attributionControl: {
          compact: true,
          customAttribution:
            mapPmtilesUrl || mapTileMode === 'online_openfreemap'
              ? '© OpenStreetMap contributors'
              : 'Natural Earth',
        },
      });
    } catch {
      // A browser can expose the API and still deny context creation.
      // Keep the same place data and allow another attempt on next visit.
      setWebglAvailable(false);
      return;
    }
    autoZoomLimit.current = mapAutoZoomLimit(styleConfig);
    mapInstanceRef.current = map;
    setMapInstanceVersion((v) => v + 1);

    // A resize during startup must not replace the pending world query
    // with a query around the temporary camera position.
    awaitingInitialFit.current = true;
    const onMoveStart = (event: MapMovementEvent) => {
      if (event.originalEvent) awaitingInitialFit.current = false;
    };
    const onMoveEnd = () => {
      if (!awaitingInitialFit.current) void loadClusters();
    };

    // A flight interpolates against the old canvas dimensions. Letting it
    // continue after a resize can move a centered marker out of the viewport.
    const onResize = () => {
      if (map.isMoving()) map.stop();
    };

    const markers = markersByIdRef.current;
    map.on('resize', onResize);
    map.on('movestart', onMoveStart);
    map.on('moveend', onMoveEnd);

    return () => {
      map.off('resize', onResize);
      map.off('movestart', onMoveStart);
      map.off('moveend', onMoveEnd);
      for (const entry of markers.values()) {
        entry.marker.remove();
      }
      markers.clear();
      map.remove();
      mapInstanceRef.current = null;
    };
  }, [webglAvailable, mapTileMode, mapPmtilesUrl, mapOnlineStyleUrl, loadClusters]);

  selectClusterRef.current = handleSelectCluster;

  useEffect(() => {
    if (selectedCluster) closeButton.current?.focus({ preventScroll: true });
  }, [selectedCluster]);

  // Reconcile DOM cluster markers in-place by cluster.id so panning/zooming never blinks stationary markers.
  useEffect(() => {
    const map = mapInstanceRef.current;
    if (!webglAvailable || !map) return;

    // The world response and renderer can arrive in either order. Fit only
    // once per map, preserving pans and zooms on later library refreshes.
    if (awaitingInitialFit.current && clusters.length) {
      awaitingInitialFit.current = false;
      fitLibrary(map, clusters, false, autoZoomLimit.current);
    }

    const mapEntries = markersByIdRef.current;
    const nextIds = new Set<string>();

    for (const cluster of clusters) {
      nextIds.add(cluster.id);
      const existing = mapEntries.get(cluster.id);
      if (existing) {
        existing.cluster = cluster;
        existing.marker.setLngLat([cluster.lon, cluster.lat]);
        const nextLabel = `${clusterDisplayLabel(cluster)} (${plural(cluster.count, 'photo')})`;
        existing.el.setAttribute('aria-label', nextLabel);
        existing.img.alt = clusterDisplayLabel(cluster);
        const nextSrc = mediaThumbUrl(cluster.cover_asset_id, cluster.cover_thumb_v);
        if (existing.img.getAttribute('src') !== nextSrc) {
          existing.img.src = nextSrc;
        }
        existing.badge.textContent = String(cluster.count);
        continue;
      }

      const el = document.createElement('button');
      el.type = 'button';
      el.className = 'map-cluster-marker';
      el.setAttribute(
        'aria-label',
        `${clusterDisplayLabel(cluster)} (${plural(cluster.count, 'photo')})`,
      );

      const img = document.createElement('img');
      img.src = mediaThumbUrl(cluster.cover_asset_id, cluster.cover_thumb_v);
      img.alt = clusterDisplayLabel(cluster);
      img.loading = 'lazy';
      img.decoding = 'async';
      el.appendChild(img);

      const badge = document.createElement('span');
      badge.className = 'map-cluster-count';
      badge.textContent = String(cluster.count);
      el.appendChild(badge);

      const marker = new Marker({ element: el }).setLngLat([cluster.lon, cluster.lat]).addTo(map);
      const entry = { marker, el, img, badge, cluster };
      el.addEventListener('click', () => {
        selectClusterRef.current(entry.cluster, el);
      });
      mapEntries.set(cluster.id, entry);
    }

    for (const [id, entry] of mapEntries.entries()) {
      if (!nextIds.has(id)) {
        entry.marker.remove();
        mapEntries.delete(id);
      }
    }
  }, [webglAvailable, clusters, mapInstanceVersion]);

  const stripAssetIds = useMemo(() => strip?.items.map((a) => a.id) ?? [], [strip]);
  const online = config?.tile_mode === 'online_openfreemap';
  const provider = online ? 'OpenFreeMap' : config?.pmtiles_url ? 'PMTiles' : 'Natural Earth';
  const totalGeotagged = config?.total_geotagged ?? 0;

  const hasSelectedCluster = Boolean(selectedCluster);
  useEffect(() => {
    if (!hasSelectedCluster) return;
    const layer = pushEscapeLayer();
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape' && isTopEscapeLayer(layer)) {
        event.preventDefault();
        event.stopPropagation();
        closeStrip();
      }
    };
    document.addEventListener('keydown', onKeyDown);
    return () => {
      document.removeEventListener('keydown', onKeyDown);
      popEscapeLayer(layer);
    };
  }, [hasSelectedCluster, closeStrip]);

  return (
    <div className="map-view-shell">
      <div className="map-status-pill" data-testid="map-status-pill">
        <h1 className="row" style={{ gap: 5, margin: 0, fontSize: 'inherit' }} title={provider}>
          {online ? (
            <Globe size={13} aria-hidden="true" />
          ) : (
            <MapPin size={13} aria-hidden="true" />
          )}
          {online ? 'Online Map' : 'Offline Map'}
        </h1>
        <Badge tone={totalGeotagged > 0 ? 'ok' : 'muted'}>{totalGeotagged} geotagged</Badge>
        <button type="button" className="button" ref={fitButton} onClick={handleFitAll}>
          <Maximize2 size={11} />
          <span>Fit All</span>
        </button>
      </div>

      {error && (
        <div
          className="error-banner error-banner-dismissible"
          role="alert"
          style={{ margin: '58px 16px 0' }}
        >
          <span>{error}</span>
          <button type="button" className="button" onClick={() => void loadInitialMap()}>
            Retry
          </button>
        </div>
      )}

      {loading && !config ? (
        <div className="view-loading" role="status" style={{ paddingTop: 72 }}>
          Loading map &amp; GPS clusters…
        </div>
      ) : webglAvailable ? (
        <div ref={mapContainerRef} className="map-canvas" data-testid="map-canvas" />
      ) : (
        <div ref={listRef} className="map-fallback-list" data-testid="map-fallback-list">
          {!clusters.length && loading ? (
            <div className="view-loading" role="status">
              Loading places…
            </div>
          ) : !clusters.length && error ? null : !clusters.length ? (
            <EmptyState
              icon={<MapPin size={28} strokeWidth={1.3} />}
              title="No Geotagged Photos in View"
              description="Photos with a location show up here."
            />
          ) : (
            clusters.map((cluster) => {
              const label = clusterDisplayLabel(cluster);
              const isSelected = selectedCluster?.id === cluster.id;
              return (
                <button
                  key={cluster.id}
                  aria-pressed={isSelected}
                  type="button"
                  className="card card-body row"
                  style={{
                    justifyContent: 'space-between',
                    textAlign: 'left',
                    borderColor: isSelected ? '#e5e5e5' : undefined,
                  }}
                  onClick={(event) => handleSelectCluster(cluster, event.currentTarget)}
                >
                  <div className="row" style={{ gap: 12, minWidth: 0 }}>
                    <img
                      src={mediaThumbUrl(cluster.cover_asset_id, cluster.cover_thumb_v)}
                      alt=""
                      width={44}
                      height={44}
                      loading="lazy"
                      decoding="async"
                      style={{ borderRadius: 6, objectFit: 'cover', flexShrink: 0 }}
                    />
                    <div style={{ minWidth: 0 }}>
                      <div style={{ fontWeight: 600, fontSize: 13 }}>{label}</div>
                      <div className="view-subtitle" style={{ marginTop: 2 }}>
                        {cluster.lat.toFixed(3)}, {cluster.lon.toFixed(3)}
                      </div>
                    </div>
                  </div>
                  <Badge tone="info">{plural(cluster.count, 'photo')}</Badge>
                </button>
              );
            })
          )}
        </div>
      )}

      {selectedCluster && (
        <section
          className="map-photo-strip"
          aria-busy={loadingStrip}
          aria-label={`Photos in ${clusterDisplayLabel(selectedCluster)}`}
        >
          <div className="row" style={{ justifyContent: 'space-between', gap: 8 }}>
            <div className="row" style={{ gap: 8 }}>
              <strong className="map-place-name" title={clusterDisplayLabel(selectedCluster)}>
                {clusterDisplayLabel(selectedCluster)}
              </strong>
              <Badge>{plural(strip?.total_count ?? selectedCluster.count, 'photo')}</Badge>
            </div>
            <button
              type="button"
              className="icon-button"
              aria-label="Close cluster photos"
              ref={closeButton}
              onClick={() => closeStrip()}
            >
              <X size={15} />
            </button>
          </div>

          {failedPage && (
            <div className="row" role="alert" style={{ flexWrap: 'wrap', gap: 8 }}>
              Could not load photos here.
              <button
                type="button"
                className="button"
                onClick={() => void loadStrip(selectedCluster, failedPage)}
              >
                Retry photos
              </button>
            </div>
          )}
          {loadingStrip && !strip ? (
            <div
              className="view-subtitle"
              role="status"
              style={{ minHeight: 76, display: 'flex', alignItems: 'center' }}
            >
              Loading cluster photos…
            </div>
          ) : !strip?.items.length ? (
            failedPage ? null : (
              <div
                className="view-subtitle"
                style={{ minHeight: 76, display: 'flex', alignItems: 'center' }}
              >
                No photos found in this cluster.
              </div>
            )
          ) : (
            <div
              key={strip.history.at(-1)?.cursor ?? 'first'}
              className="map-photo-strip-grid"
              style={{ opacity: loadingStrip ? 0.65 : 1, transition: 'opacity 140ms ease' }}
            >
              {strip.items.map((asset) => {
                const title = asset.title || formatDateTime(asset.capture_at_ms);
                return (
                  <button
                    key={asset.id}
                    type="button"
                    className="chat-hit-thumb"
                    style={{ width: 76, height: 76, flexShrink: 0 }}
                    aria-label={`Open ${title}`}
                    onClick={() => openLightbox(asset.id, stripAssetIds)}
                  >
                    <img
                      src={mediaThumbUrl(asset.id, asset.thumb_v)}
                      alt={title}
                      loading="lazy"
                      decoding="async"
                    />
                  </button>
                );
              })}
            </div>
          )}
          {strip && strip.items.length > 0 && (strip.next_cursor || strip.history.length > 0) ? (
            <div className="map-strip-pages" role="group" aria-label="Place photo pages">
              <button
                type="button"
                className="icon-button"
                aria-label="Previous photos at this place"
                disabled={loadingStrip || !strip.history.length}
                onClick={() => void loadStrip(selectedCluster, strip.history.slice(0, -1))}
              >
                <ChevronLeft size={18} />
              </button>
              <span className="view-subtitle" aria-live="polite">
                {(stripStart + 1).toLocaleString()}
                {strip.items.length > 1 &&
                  `–${(stripStart + strip.items.length).toLocaleString()}`}{' '}
                of {plural(strip.total_count, 'photo')}
              </span>
              <button
                type="button"
                className="icon-button"
                aria-label="Next photos at this place"
                disabled={loadingStrip || !strip.next_cursor}
                onClick={() => {
                  if (strip.next_cursor)
                    void loadStrip(selectedCluster, [
                      ...strip.history,
                      {
                        cursor: strip.next_cursor,
                        start: stripStart + strip.items.length,
                        total: strip.total_count,
                      },
                    ]);
                }}
              >
                <ChevronRight size={18} />
              </button>
            </div>
          ) : strip && strip.items.length > 0 && strip.total_count > strip.items.length ? (
            <div className="view-subtitle">
              Showing {strip.items.length.toLocaleString()} of {plural(strip.total_count, 'photo')}
            </div>
          ) : null}
        </section>
      )}
    </div>
  );
};
