import { ResourcePanel } from '../components/ResourceControls';
import React, { useCallback, useEffect, useRef, useState } from 'react';
import { getCurrentWebviewWindow } from '@tauri-apps/api/webviewWindow';
import { Check, Copy, ExternalLink, Pause, Play, Power, QrCode } from 'lucide-react';
import { Badge, type BadgeTone } from '../components/ui';
import {
  ApiClientError,
  WsClient,
  getAuthStatus,
  getAiModelsDashboard,
  getSystemInfo,
  pauseAiIndexing,
  resumeAiIndexing,
  systemQrUrl,
} from '../lib/api';
import { withConnectionDeadline } from '../lib/connection';
import { formatBytes, formatUptime } from '../lib/format';
import { copyToClipboard, isTauri, openExternalUrl, quitApp, showMainWindow } from '../lib/tauri';
import type {
  AiModelsDashboardResponse,
  PowerState,
  SystemInfoResponse,
  ThrottleStatus,
  WsServerEvent,
} from '../types/api';

interface LiveTrayStats {
  uptimeSecs: number;
  ramBytes: number;
  dbSizeBytes: number;
}

function resolvePowerBadge(
  throttle: ThrottleStatus | null,
  power: PowerState | null,
): { label: string; tone: BadgeTone } {
  if (throttle?.active) {
    switch (throttle.reason) {
      case 'sleep':
        return { label: 'Sleeping', tone: 'warn' };
      case 'battery':
        return { label: 'Paused (Battery)', tone: 'warn' };
      case 'fullscreen':
        return { label: 'Paused (Full-screen app)', tone: 'warn' };
      case 'high_cpu':
        return { label: 'Throttled (High CPU)', tone: 'warn' };
      default:
        return { label: 'Throttled', tone: 'warn' };
    }
  }
  if (power?.sleeping) {
    return { label: 'Sleeping', tone: 'warn' };
  }
  if (power?.on_battery || throttle?.on_battery) {
    return { label: 'On Battery', tone: 'warn' };
  }
  return { label: 'AC Power', tone: 'ok' };
}

export const TrayApp: React.FC = () => {
  const [systemInfo, setSystemInfo] = useState<SystemInfoResponse | null>(null);
  const [aiDashboard, setAiDashboard] = useState<AiModelsDashboardResponse | null>(null);
  const [liveStats, setLiveStats] = useState<LiveTrayStats | null>(null);
  const [powerState, setPowerState] = useState<PowerState | null>(null);
  const [throttleState, setThrottleState] = useState<ThrottleStatus | null>(null);
  const [tailscaleUrl, setTailscaleUrl] = useState<string | null>(null);
  const [wsConnected, setWsConnected] = useState(false);
  const [statusLabel, setStatusLabel] = useState<
    'Online' | 'Starting' | 'PIN Locked' | 'Signed out' | 'Session changed' | 'Offline'
  >('Starting');
  const [error, setError] = useState<string | null>(null);
  const [copiedUrl, setCopiedUrl] = useState<string | null>(null);
  const [qrOpen, setQrOpen] = useState(false);
  const [selectedQrUrl, setSelectedQrUrl] = useState<string | null>(null);
  const [togglingAi, setTogglingAi] = useState(false);
  const wsRef = useRef<WsClient | null>(null);
  const qrBoxRef = useRef<HTMLDivElement | null>(null);
  const loadSeqRef = useRef(0);
  const activeLoad = useRef<AbortController | null>(null);
  const copyTimer = useRef<number | undefined>(undefined);
  const mountedRef = useRef(true);

  const disconnectLiveSocket = useCallback(() => {
    if (wsRef.current) {
      wsRef.current.disconnect();
      wsRef.current = null;
    }
    setWsConnected(false);
  }, []);

  const clearTray = useCallback(() => {
    ++loadSeqRef.current;
    activeLoad.current?.abort();
    activeLoad.current = null;
    disconnectLiveSocket();
    window.clearTimeout(copyTimer.current);
    setSystemInfo(null);
    setAiDashboard(null);
    setLiveStats(null);
    setPowerState(null);
    setThrottleState(null);
    setTailscaleUrl(null);
    setQrOpen(false);
    setSelectedQrUrl(null);
    setCopiedUrl(null);
    setTogglingAi(false);
    setStatusLabel('Starting');
    setError(null);
  }, [disconnectLiveSocket]);

  const connectLiveSocket = useCallback(() => {
    if (wsRef.current || !mountedRef.current) return;
    const client = new WsClient({
      onSessionChange: () => {
        if (!mountedRef.current || wsRef.current !== client) return;
        clearTray();
        setStatusLabel('Session changed');
        setError('Open the main window to refresh your session.');
      },
      onConnectionChange: (connected) => {
        if (mountedRef.current && wsRef.current === client) setWsConnected(connected);
      },
      onEvent: (event: WsServerEvent) => {
        if (!mountedRef.current || wsRef.current !== client) return;
        if (event.type === 'heartbeat') {
          setLiveStats({
            uptimeSecs: event.uptime_secs,
            ramBytes: event.process_ram_bytes,
            dbSizeBytes: event.db_size_bytes,
          });
        } else if (event.type === 'power_state_changed') {
          setPowerState(event.power);
        } else if (event.type === 'throttle_state_changed') {
          setThrottleState(event.throttle);
          setPowerState((prev) => ({
            sleeping: prev?.sleeping ?? false,
            display_asleep: prev?.display_asleep ?? false,
            session_locked: prev?.session_locked ?? false,
            on_battery: event.throttle.on_battery,
          }));
        } else if (event.type === 'tailscale_status_changed') {
          setTailscaleUrl(event.status.serve_active ? event.status.https_url : null);
        } else if (event.type === 'ai_state_changed') {
          setAiDashboard((prev) =>
            prev
              ? {
                  ...prev,
                  state: {
                    ...prev.state,
                    active_vision_tier: event.active_vision_tier,
                    staging_vision_tier: event.staging_vision_tier,
                    paused: event.paused,
                    updated_at_ms: Date.now(),
                  },
                }
              : prev,
          );
        }
      },
    });
    wsRef.current = client;
    client.connect();
  }, [clearTray]);

  const loadTrayState = useCallback(async () => {
    clearTray();
    const seq = loadSeqRef.current;
    const controller = new AbortController();
    activeLoad.current = controller;
    try {
      // Only the main window signs in. Opening a status popover must never
      // create a desktop session or change the profile selected there.
      const result = await withConnectionDeadline(async (signal) => {
        const status = await getAuthStatus(signal);
        if (!status.authenticated) return { status };
        const [sys, ai] = await Promise.all([
          getSystemInfo(signal),
          status.user?.role === 'admin'
            ? getAiModelsDashboard(signal).catch((err: unknown) => {
                if (err instanceof ApiClientError && (err.status === 401 || err.status === 403))
                  throw err;
                return null;
              })
            : null,
        ]);
        return { status, sys, ai };
      }, controller);
      if (seq !== loadSeqRef.current) return;
      if (!result.sys) {
        const { initialized, desktop_pin_lock } = result.status;
        setStatusLabel(!initialized ? 'Starting' : desktop_pin_lock ? 'PIN Locked' : 'Signed out');
        setError(
          !initialized
            ? 'Complete setup in the main window.'
            : 'Sign in to TruongPhoto in the main window to see its status here.',
        );
        return;
      }
      const { sys, ai } = result;
      setSystemInfo(sys);
      setPowerState(sys.power);
      setThrottleState(sys.throttle ?? null);
      setTailscaleUrl(sys.tailscale_url ?? null);
      setAiDashboard(ai);
      if (!ai && result.status.user?.role === 'admin') setError('Indexing status is unavailable.');
      setStatusLabel('Online');
      connectLiveSocket();
    } catch (err) {
      if (seq !== loadSeqRef.current) return;
      if (err instanceof ApiClientError && err.status === 401) {
        setStatusLabel('Signed out');
        setError('Sign in to TruongPhoto in the main window to see its status here.');
      } else {
        setStatusLabel('Offline');
        setError(err instanceof Error ? err.message : String(err));
      }
    } finally {
      if (activeLoad.current === controller) activeLoad.current = null;
    }
  }, [clearTray, connectLiveSocket]);

  useEffect(() => {
    mountedRef.current = true;
    let unlisten: (() => void) | undefined;
    let disposed = false;
    let changed = false;
    const visibility = (visible: boolean) => {
      if (disposed) return;
      changed = true;
      if (visible) void loadTrayState();
      else clearTray();
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') return;
      void getCurrentWebviewWindow()
        .hide()
        .then(() => visibility(false))
        .catch(() => {});
    };
    if (isTauri()) {
      const tray = getCurrentWebviewWindow();
      document.addEventListener('keydown', onKeyDown);
      void tray
        .listen<boolean>('tray-visibility', ({ payload }) => visibility(payload))
        .then(async (off) => {
          if (disposed) return off();
          unlisten = off;
          // The first show can precede page load. Don't let a slow visibility
          // read overwrite an event already delivered by the native window.
          const visible = await tray.isVisible();
          if (!changed) visibility(visible);
        })
        .catch(() => {
          if (!changed) visibility(true);
        });
    } else {
      visibility(true);
    }
    return () => {
      disposed = true;
      mountedRef.current = false;
      unlisten?.();
      document.removeEventListener('keydown', onKeyDown);
      clearTray();
    };
  }, [loadTrayState, clearTray]);

  // The QR code doesn't fit beside everything else, so the body only scrolls while it (or an
  // error) is shown, and opening it scrolls it into view.
  useEffect(() => {
    if (qrOpen) qrBoxRef.current?.scrollIntoView?.({ block: 'nearest' });
  }, [qrOpen, selectedQrUrl]);

  const handleCopy = async (url: string) => {
    const seq = loadSeqRef.current;
    const copied = await copyToClipboard(url);
    if (seq !== loadSeqRef.current) return;
    window.clearTimeout(copyTimer.current);
    setCopiedUrl(copied ? url : null);
    setError(
      copied
        ? null
        : 'Could not copy the address. Select the address in the QR panel to copy it manually.',
    );
    if (copied) copyTimer.current = window.setTimeout(() => setCopiedUrl(null), 2000);
    else {
      setSelectedQrUrl(url);
      setQrOpen(true);
    }
  };

  const handleToggleAiPause = async () => {
    if (!aiDashboard || togglingAi) return;
    const seq = loadSeqRef.current;
    setTogglingAi(true);
    setError(null);
    try {
      const nextState = aiDashboard.state.paused
        ? await resumeAiIndexing()
        : await pauseAiIndexing();
      if (seq === loadSeqRef.current)
        setAiDashboard((prev) => (prev ? { ...prev, state: nextState } : prev));
    } catch (err) {
      if (seq === loadSeqRef.current) setError(err instanceof Error ? err.message : String(err));
    } finally {
      if (seq === loadSeqRef.current) setTogglingAi(false);
    }
  };

  const handleOpenMain = async () => {
    if (!isTauri()) return;
    try {
      await showMainWindow();
      await getCurrentWebviewWindow()
        .hide()
        .catch(() => {});
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  };

  const handleQuit = async () => {
    if (!isTauri()) return;
    try {
      await quitApp();
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  };

  const effectiveTailscaleUrl = tailscaleUrl ?? systemInfo?.tailscale_url ?? null;
  const mdnsUrl = systemInfo?.mdns_url ?? null;
  const rawUrls = [
    ...(effectiveTailscaleUrl ? [effectiveTailscaleUrl] : []),
    ...(mdnsUrl ? [mdnsUrl] : []),
    ...(systemInfo?.lan_urls ?? []),
  ];
  const uniqueUrls = Array.from(new Set(rawUrls));
  const activeQrUrl =
    selectedQrUrl && uniqueUrls.includes(selectedQrUrl) ? selectedQrUrl : (uniqueUrls[0] ?? null);
  const powerBadge = resolvePowerBadge(throttleState, powerState ?? systemInfo?.power ?? null);

  return (
    <div
      className="app-window-frame tray-shell"
      style={{ width: '100%', height: '100%', padding: 14, gap: 10 }}
    >
      <div className="row" style={{ justifyContent: 'space-between', flexShrink: 0 }}>
        <div className="row">
          <img src="/app-icon.png" width={20} height={20} alt="" />
          <strong style={{ fontSize: 15, letterSpacing: '-0.01em' }}>TruongPhoto</strong>
        </div>
        <Badge
          tone={statusLabel === 'Online' ? 'ok' : statusLabel === 'PIN Locked' ? 'warn' : 'muted'}
        >
          {statusLabel}
        </Badge>
      </div>

      <div className="card tray-card" style={{ overflow: 'hidden', minHeight: 0 }}>
        <div className={`tray-card-scroll${qrOpen || error ? ' is-scrollable' : ''}`}>
          {systemInfo ? (
            <div className="property-field" style={{ marginBottom: 0 }}>
              <div className="property-row">
                <span>Assets</span>
                <span className="property-value">
                  {(systemInfo?.stats.asset_count ?? 0).toLocaleString()}
                </span>
              </div>
              {aiDashboard && (
                <div className="property-row">
                  <span>AI Index</span>
                  <span className="property-value">
                    {aiDashboard.queue.indexed_assets.toLocaleString()} indexed ·{' '}
                    {aiDashboard.queue.pending_assets.toLocaleString()} pending
                  </span>
                </div>
              )}
              <div className="property-row">
                <span>RAM</span>
                <span className="property-value">
                  {liveStats ? formatBytes(liveStats.ramBytes) : '—'}
                </span>
              </div>
              <div className="property-row">
                <span>Database</span>
                <span className="property-value">
                  {formatBytes(liveStats?.dbSizeBytes ?? systemInfo?.stats.db_size_bytes ?? 0)}
                </span>
              </div>
              <div className="property-row">
                <span>Uptime</span>
                <span className="property-value">
                  {liveStats ? formatUptime(liveStats.uptimeSecs) : '—'}
                </span>
              </div>
              <div className="property-row">
                <span>Telemetry</span>
                <span className="row" style={{ gap: 5 }}>
                  <span
                    className={`ws-dot ${wsConnected ? 'is-connected' : ''}`}
                    aria-hidden="true"
                  />
                  <span className="property-value">{wsConnected ? 'Live' : 'Offline'}</span>
                </span>
              </div>
              <div className="property-row">
                <span>Power</span>
                <Badge tone={powerBadge.tone}>{powerBadge.label}</Badge>
              </div>
            </div>
          ) : (
            !error && <div role="status">Checking library status…</div>
          )}

          {uniqueUrls.length > 0 && (
            <div style={{ borderTop: '1px solid var(--border)', paddingTop: 8 }}>
              <div className="row" style={{ justifyContent: 'space-between', marginBottom: 4 }}>
                <div className="workspace-label">Network Access</div>
                <button
                  type="button"
                  className="button"
                  style={{ padding: '2px 7px', minHeight: 22, fontSize: 11 }}
                  aria-pressed={qrOpen}
                  onClick={() => setQrOpen((open) => !open)}
                >
                  <QrCode size={11} />
                  <span>QR</span>
                </button>
              </div>
              <div className="stack" style={{ gap: 4 }}>
                {uniqueUrls.slice(0, 3).map((url) => {
                  const isTailscaleHttps = Boolean(
                    effectiveTailscaleUrl && url === effectiveTailscaleUrl,
                  );
                  return (
                    <div key={url} className="tray-url-row">
                      <button
                        type="button"
                        className="button button-quiet"
                        style={{
                          padding: '2px 4px',
                          minHeight: 24,
                          fontSize: 11,
                          overflow: 'hidden',
                          textOverflow: 'ellipsis',
                          minWidth: 0,
                        }}
                        onClick={() =>
                          void openExternalUrl(url).catch((err) =>
                            setError(err instanceof Error ? err.message : String(err)),
                          )
                        }
                      >
                        <ExternalLink size={11} />
                        <span>{url}</span>
                      </button>
                      <div className="row" style={{ gap: 4, flexShrink: 0 }}>
                        {isTailscaleHttps && <Badge tone="ok">HTTPS</Badge>}
                        {uniqueUrls.length > 1 && (
                          <button
                            type="button"
                            className="icon-button"
                            aria-label={`Select QR for ${url}`}
                            aria-pressed={qrOpen && activeQrUrl === url}
                            onClick={() => {
                              setSelectedQrUrl(url);
                              setQrOpen(true);
                            }}
                          >
                            <QrCode size={11} />
                          </button>
                        )}
                        <button
                          type="button"
                          className="icon-button"
                          aria-label={`Copy ${url}`}
                          onClick={() => void handleCopy(url)}
                        >
                          {copiedUrl === url ? <Check size={12} /> : <Copy size={12} />}
                        </button>
                      </div>
                    </div>
                  );
                })}
              </div>

              {qrOpen && activeQrUrl && (
                <div className="tray-qr-box" ref={qrBoxRef}>
                  <img className="qr-image" src={systemQrUrl(activeQrUrl)} alt="QR code" />
                  <div
                    className="view-subtitle"
                    style={{
                      marginTop: 0,
                      fontSize: 10,
                      textAlign: 'center',
                      userSelect: 'text',
                      overflowWrap: 'anywhere',
                    }}
                  >
                    {activeQrUrl}
                  </div>
                </div>
              )}
            </div>
          )}

          {error && (
            <div className="error-banner" role="alert" style={{ marginBottom: 0 }}>
              {error}
              {(!systemInfo || !aiDashboard) && (
                <button type="button" className="button" onClick={() => void loadTrayState()}>
                  Retry
                </button>
              )}
            </div>
          )}
        </div>

        <div className="tray-actions" style={{ flexShrink: 0 }}>
          {aiDashboard && <ResourcePanel variant="tray" />}
          {aiDashboard && (
            <div className="tray-actions-row">
              <button
                type="button"
                className="button"
                disabled={togglingAi}
                onClick={() => void handleToggleAiPause()}
              >
                {aiDashboard.state.paused ? <Play size={13} /> : <Pause size={13} />}
                <span>{aiDashboard.state.paused ? 'Resume indexing' : 'Pause indexing'}</span>
              </button>
            </div>
          )}
          <div className="tray-actions-row">
            <button
              type="button"
              className="button button-primary"
              onClick={() => void handleOpenMain()}
            >
              Open TruongPhoto
            </button>
            <button type="button" className="button" onClick={() => void handleQuit()}>
              <Power size={13} />
              Quit
            </button>
          </div>
        </div>
      </div>
    </div>
  );
};
