import { observeVisibility, pageHidden } from '../lib/pageVisibility';
import { RecentExports } from './RecentExports';
import { ResourcePanel } from '../components/ResourceControls';
import React, { useEffect, useState } from 'react';
import {
  Activity,
  ArrowLeft,
  Check,
  Copy,
  Cpu,
  FolderOpen,
  HardDrive,
  Pause,
  Play,
  RefreshCw,
  Server,
  Sparkles,
  Wifi,
  X,
} from 'lucide-react';
import { pauseAiIndexing, resumeAiIndexing, scanAllFolders } from '../lib/api';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../lib/escapeStack';
import { askAiLabel, searchQualityLabel } from '../lib/aiCatalog';
import { formatBytes, formatRelativeTime, formatUptime } from '../lib/format';
import { MOTION_NORMAL_MS, useLeaving } from '../lib/motion';
import { cycleDialogTab, focusDialog } from '../lib/dialogFocus';
import { copyToClipboard, openExternalUrl } from '../lib/tauri';
import { notifyError, notifyInfo, notifySuccess } from '../store/feedback';
import { useAppStore, watchAiDashboard } from '../store/useAppStore';
import { AssetInspector } from './AssetInspector';
import { Badge } from './ui';

type InspectorProps = { open: boolean; onClose: () => void };

export const InspectorDrawer: React.FC<InspectorProps> = (props) => {
  // Keep the panel through its exit transition. A closed panel should not
  // render a whole folder list or subscribe to server and indexing updates.
  const [present, setPresent] = useState(props.open);
  useEffect(() => {
    if (props.open) {
      setPresent(true);
      return;
    }
    if (!present) return;
    const timer = window.setTimeout(() => setPresent(false), MOTION_NORMAL_MS);
    return () => window.clearTimeout(timer);
  }, [present, props.open]);
  return props.open || present ? <InspectorPanel {...props} /> : null;
};

const InspectorPanel: React.FC<InspectorProps> = ({ open, onClose }) => {
  const dialog = React.useRef<HTMLDivElement>(null);
  const user = useAppStore((s) => s.user);
  const folders = useAppStore((s) => s.folders);
  const systemInfo = useAppStore((s) => s.systemInfo);
  const liveMetricsStore = useAppStore((s) => (open ? s.liveMetrics : null));
  const powerState = useAppStore((s) => s.powerState);
  const throttleStatus = useAppStore((s) => s.throttleStatus);
  const wsConnected = useAppStore((s) => s.wsConnected);
  const activeJobs = useAppStore((s) => s.activeJobs);
  const aiDashboard = useAppStore((s) => s.aiDashboard);
  const aiBusy = useAppStore((s) => s.aiBusy);
  const selectedAssetId = useAppStore((s) => s.selectedAssetId);

  // Preserve the last liveMetrics snapshot while the drawer slides closed so numbers don't flash to "—".
  const lastLiveMetricsRef = React.useRef(liveMetricsStore);
  if (open && liveMetricsStore) {
    lastLiveMetricsRef.current = liveMetricsStore;
  }
  const liveMetrics = open ? liveMetricsStore : lastLiveMetricsRef.current;

  const selectAsset = useAppStore((s) => s.selectAsset);
  const refreshSystemInfo = useAppStore((s) => s.refreshSystemInfo);
  const refreshFolders = useAppStore((s) => s.refreshFolders);
  const refreshAiDashboard = useAppStore((s) => s.refreshAiDashboard);

  const isAdmin = user?.role === 'admin';
  const statusOpen = open && !selectedAssetId;
  const [refreshing, setRefreshing] = useState(false);
  const [togglingAi, setTogglingAi] = useState(false);
  const [scanningAll, setScanningAll] = useState(false);
  const [copiedUrl, setCopiedUrl] = useState<string | null>(null);

  // Keep status & AI telemetry fresh whenever the drawer opens.
  useEffect(() => {
    if (!statusOpen) return;
    void refreshSystemInfo().catch(() => {});
    if (isAdmin) {
      void refreshAiDashboard().catch(() => {});
    }
  }, [isAdmin, statusOpen, refreshAiDashboard, refreshSystemInfo]);

  // AI progress events refresh the queue numbers only while this drawer shows them.
  useEffect(() => {
    if (!statusOpen || !isAdmin) return;
    const stopWatching = watchAiDashboard();
    // Events that arrived while the window was hidden were skipped: catch up on return.
    const onVisibilityChange = () => {
      if (!pageHidden()) void refreshAiDashboard().catch(() => {});
    };
    const stopObserving = observeVisibility(onVisibilityChange);
    return () => {
      stopWatching();
      stopObserving();
    };
  }, [isAdmin, statusOpen, refreshAiDashboard]);

  useEffect(() => {
    if (!open) return;
    const layer = pushEscapeLayer();
    const restoreFocus = focusDialog(dialog.current, '[aria-label="Close panel"]');
    const onKeyDown = (event: KeyboardEvent) => {
      if (!isTopEscapeLayer(layer)) return;
      cycleDialogTab(event, dialog.current);
      if (event.key === 'Escape') {
        event.preventDefault();
        event.stopPropagation();
        onClose();
      }
    };
    document.addEventListener('keydown', onKeyDown);
    return () => {
      document.removeEventListener('keydown', onKeyDown);
      popEscapeLayer(layer);
      restoreFocus();
    };
  }, [open, onClose]);

  const effectivePower = powerState ?? systemInfo?.power ?? null;
  const showingAsset = Boolean(selectedAssetId);
  const jobList = Object.values(activeJobs);
  const shownJobs = useLeaving(jobList, (j) => j.job_id);

  const totalRam = systemInfo?.hardware.total_ram_bytes ?? 0;
  const procRam = liveMetrics?.process_ram_bytes ?? 0;
  const ramPct =
    totalRam > 0 && procRam > 0 ? Math.min(100, Math.max(2, (procRam / totalRam) * 100)) : 0;
  const cpuPct = liveMetrics?.process_cpu_percent ?? 0;
  const systemCpuPct = liveMetrics?.system_cpu_percent ?? 0;
  const hasCpu = Boolean(liveMetrics) && (cpuPct > 0 || systemCpuPct > 0);

  const queue = aiDashboard?.queue ?? null;
  const aiState = aiDashboard?.state ?? null;
  const totalAssets = queue
    ? queue.indexed_assets + queue.pending_assets
    : (systemInfo?.stats.asset_count ?? 0);
  const indexedAssets = queue?.indexed_assets ?? 0;
  const aiPct =
    totalAssets > 0 ? Math.min(100, Math.round((indexedAssets / totalAssets) * 100)) : 100;
  const stagingTier = aiState?.staging_vision_tier ?? null;
  const stagingDone = queue && stagingTier ? Math.max(0, totalAssets - queue.staging_remaining) : 0;
  const stagingPct =
    stagingTier && totalAssets > 0
      ? Math.min(100, Math.round((stagingDone / totalAssets) * 100))
      : 0;

  const handleRefreshAll = async () => {
    setRefreshing(true);
    try {
      await Promise.all([
        refreshSystemInfo(),
        refreshFolders(),
        isAdmin ? refreshAiDashboard() : Promise.resolve(),
      ]);
    } catch (err) {
      notifyError(err, 'Could not refresh status');
    } finally {
      setRefreshing(false);
    }
  };

  const handleToggleAiPause = async () => {
    if (!isAdmin || !aiState) return;
    setTogglingAi(true);
    try {
      if (aiState.paused) {
        await resumeAiIndexing();
        notifySuccess('Resumed AI analysis');
      } else {
        await pauseAiIndexing();
        notifySuccess('Paused AI analysis');
      }
      await refreshAiDashboard();
    } catch (err) {
      notifyError(err, 'Could not toggle AI indexing');
    } finally {
      setTogglingAi(false);
    }
  };

  const handleScanAll = async () => {
    if (!isAdmin) return;
    setScanningAll(true);
    try {
      const res = await scanAllFolders();
      const count = res.job_ids.length;
      notifySuccess(`Queued scan for ${count} folder${count === 1 ? '' : 's'}`);
    } catch (err) {
      notifyError(err, 'Could not start folder scan');
    } finally {
      setScanningAll(false);
    }
  };

  const handleCopyUrl = async (url: string) => {
    const ok = await copyToClipboard(url);
    if (ok) {
      setCopiedUrl(url);
      window.setTimeout(() => setCopiedUrl((cur) => (cur === url ? null : cur)), 1800);
    } else {
      notifyInfo(url);
    }
  };

  const databaseBytes = liveMetrics?.db_size_bytes || systemInfo?.stats.db_size_bytes || 0;
  const accessUrls: { label: string; url: string }[] = [];
  if (systemInfo?.tailscale_url) {
    accessUrls.push({ label: 'Tailscale HTTPS', url: systemInfo.tailscale_url });
  }
  if (systemInfo?.mdns_url) {
    accessUrls.push({ label: 'Local mDNS', url: systemInfo.mdns_url });
  }
  for (const url of systemInfo?.lan_urls ?? []) {
    accessUrls.push({ label: 'LAN', url });
  }

  return (
    <div
      ref={dialog}
      tabIndex={-1}
      className="inspector-drawer status-drawer"
      role={open ? 'dialog' : undefined}
      aria-modal={open ? true : undefined}
      aria-label={showingAsset ? 'Photo details' : 'Server status and activity'}
    >
      <div className="inspector-heading">
        <div className="row" style={{ gap: 8, minWidth: 0 }}>
          {showingAsset ? (
            <button
              type="button"
              className="button button-quiet"
              style={{ minHeight: 26, padding: '2px 8px', fontSize: 12 }}
              onClick={() => {
                selectAsset(null);
                dialog.current
                  ?.querySelector<HTMLButtonElement>('[aria-label="Close panel"]')
                  ?.focus();
              }}
            >
              <ArrowLeft size={13} />
              <span>Server Status</span>
            </button>
          ) : (
            <h2 className="row" style={{ gap: 7, margin: 0, font: 'inherit' }}>
              <span
                className={`status-live-dot${wsConnected ? ' is-online' : ' is-offline'}${jobList.length > 0 ? ' is-busy' : ''}`}
                aria-hidden="true"
              />
              <span>Server Status</span>
            </h2>
          )}
        </div>

        <div className="row" style={{ gap: 4 }}>
          {!showingAsset && (
            <button
              type="button"
              className="icon-button"
              aria-label="Refresh server status"
              title="Refresh status"
              disabled={refreshing}
              onClick={() => void handleRefreshAll()}
            >
              <RefreshCw size={14} className={refreshing ? 'spin-icon' : undefined} />
            </button>
          )}
          <button type="button" className="icon-button" aria-label="Close panel" onClick={onClose}>
            <X size={16} />
          </button>
        </div>
      </div>

      {open && showingAsset && selectedAssetId ? (
        <AssetInspector assetId={selectedAssetId} />
      ) : (
        <div className="property-inspector status-drawer-body">
          {/* 1. Server Health Hero Card */}
          <div className="status-hero-card">
            <div className="row" style={{ justifyContent: 'space-between', gap: 8 }}>
              <div className="row" style={{ gap: 8 }}>
                <Server size={15} className="status-section-icon" />
                <div>
                  <div style={{ fontWeight: 600, fontSize: 13 }}>
                    {systemInfo?.hostname || 'TruongPhoto Server'}
                  </div>
                  <div className="view-subtitle" style={{ marginTop: 1, fontSize: 11 }}>
                    v{systemInfo?.version ?? '1.0.0'} · {systemInfo?.platform ?? 'local'} /{' '}
                    {systemInfo?.arch ?? ''}
                  </div>
                </div>
              </div>
              <Badge tone={wsConnected ? 'ok' : 'warn'}>
                {wsConnected ? 'Online' : 'Reconnecting'}
              </Badge>
            </div>

            <div className="status-stat-grid">
              <div className="status-stat-cell">
                <span className="status-stat-label">Library</span>
                <strong className="status-stat-value">
                  {(systemInfo?.stats.asset_count ?? 0).toLocaleString()}
                </strong>
              </div>
              <div className="status-stat-cell">
                <span className="status-stat-label">{isAdmin ? 'Database' : 'Folders'}</span>
                <strong className="status-stat-value">
                  {isAdmin
                    ? databaseBytes > 0
                      ? formatBytes(databaseBytes)
                      : 'Measuring…'
                    : (systemInfo?.stats.folder_count ?? 0).toLocaleString()}
                </strong>
              </div>
              <div className="status-stat-cell">
                <span className="status-stat-label">Uptime</span>
                <strong className="status-stat-value">
                  {liveMetrics ? formatUptime(liveMetrics.uptime_secs) : '—'}
                </strong>
              </div>
            </div>
          </div>

          {isAdmin && (
            <>
              {open && <ResourcePanel variant="status" />}
              <section className="status-section">
                <div className="row" style={{ justifyContent: 'space-between', marginBottom: 8 }}>
                  <h3 style={{ margin: 0 }} className="row">
                    <Sparkles size={12} style={{ marginRight: 5 }} />
                    <span>AI &amp; Activity</span>
                  </h3>
                  {aiState && (
                    <Badge
                      tone={
                        aiState.paused ? 'warn' : queue && queue.pending_assets > 0 ? 'info' : 'ok'
                      }
                    >
                      {aiState.paused
                        ? 'Paused'
                        : queue && queue.pending_assets > 0
                          ? `${aiBusy ? 'Analyzing · ' : ''}${queue.pending_assets.toLocaleString()} left`
                          : 'Up to Date'}
                    </Badge>
                  )}
                </div>

                {queue && (
                  <div className="property-field" style={{ gap: 8 }}>
                    {aiState?.paused && <div className="status-ai-explainer">Paused</div>}
                    <div className="property-row">
                      <span>Photos analyzed</span>
                      <span className="property-value">
                        {indexedAssets.toLocaleString()} / {totalAssets.toLocaleString()} ({aiPct}%)
                      </span>
                    </div>
                    <div
                      className="status-meter-track"
                      role="progressbar"
                      aria-label="Photos analyzed"
                      aria-valuenow={aiPct}
                      aria-valuemin={0}
                      aria-valuemax={100}
                    >
                      <div className="status-meter-fill" style={{ width: `${aiPct}%` }} />
                    </div>
                    {stagingTier && (
                      <>
                        <div className="property-row" style={{ fontSize: 11.5 }}>
                          <span>Upgrading Smart Search to {searchQualityLabel(stagingTier)}</span>
                          <span className="property-value">
                            {stagingDone.toLocaleString()} / {totalAssets.toLocaleString()} (
                            {stagingPct}%)
                          </span>
                        </div>
                        <div
                          className="status-meter-track"
                          role="progressbar"
                          aria-label={`Smart Search upgrade to ${searchQualityLabel(stagingTier)}`}
                          aria-valuenow={stagingPct}
                          aria-valuemin={0}
                          aria-valuemax={100}
                        >
                          <div
                            className="status-meter-fill is-accent"
                            style={{ width: `${stagingPct}%` }}
                          />
                        </div>
                      </>
                    )}
                    <div className="property-row" style={{ fontSize: 11.5 }}>
                      <span>AI settings</span>
                      <span className="property-value">
                        Search {searchQualityLabel(aiState?.active_vision_tier)} · Ask AI{' '}
                        {askAiLabel(aiState?.active_chat_tier)}
                      </span>
                    </div>
                  </div>
                )}

                {shownJobs.length > 0 && (
                  <div className="stack" style={{ gap: 6, marginTop: 8 }}>
                    {shownJobs.map(({ item: job, leaving }) => {
                      const pct =
                        job.total && job.total > 0
                          ? Math.min(100, Math.round((job.processed / job.total) * 100))
                          : null;
                      return (
                        <div
                          key={job.job_id}
                          className={`status-job-row row-enter${leaving ? ' is-leaving' : ''}`}
                        >
                          <div
                            className="row"
                            style={{ justifyContent: 'space-between', fontSize: 12 }}
                          >
                            <span className="row" style={{ gap: 6 }}>
                              <Activity size={12} />
                              <span>{job.kind.replace(/_/g, ' ')}</span>
                            </span>
                            <span className="property-value">
                              {job.total ? `${job.processed}/${job.total}` : `${job.processed}`}
                            </span>
                          </div>
                          {pct !== null && (
                            <div className="status-meter-track">
                              <div
                                className="status-meter-fill is-accent"
                                style={{ width: `${pct}%` }}
                              />
                            </div>
                          )}
                        </div>
                      );
                    })}
                  </div>
                )}

                <div className="row" style={{ gap: 6, marginTop: 10 }}>
                  {aiState && (
                    <button
                      type="button"
                      className="button"
                      style={{ flex: 1, justifyContent: 'center' }}
                      disabled={togglingAi}
                      onClick={() => void handleToggleAiPause()}
                    >
                      {aiState.paused ? <Play size={13} /> : <Pause size={13} />}
                      <span>{aiState.paused ? 'Resume AI' : 'Pause indexing'}</span>
                    </button>
                  )}
                  <button
                    type="button"
                    className="button"
                    style={{ flex: 1, justifyContent: 'center' }}
                    disabled={scanningAll}
                    onClick={() => void handleScanAll()}
                  >
                    <RefreshCw size={13} className={scanningAll ? 'spin-icon' : undefined} />
                    <span>Rescan</span>
                  </button>
                </div>
              </section>

              {open && <RecentExports />}

              {/* 3. Resources & Power */}
              <section className="status-section">
                <h3 className="row">
                  <Cpu size={12} style={{ marginRight: 5 }} />
                  <span>Resources</span>
                </h3>
                <div className="property-field" style={{ gap: 8 }}>
                  <div className="property-row">
                    <span>CPU</span>
                    <span className="property-value">
                      {hasCpu ? `${Math.round(cpuPct)}%` : '—'}
                      {hasCpu ? ` · computer ${Math.round(systemCpuPct)}%` : ''}
                    </span>
                  </div>
                  <div className="status-meter-track">
                    <div
                      className="status-meter-fill"
                      style={{ width: `${hasCpu ? Math.min(100, Math.max(2, cpuPct)) : 0}%` }}
                    />
                  </div>
                  <div className="property-row">
                    <span>Server + chat RAM</span>
                    <span className="property-value">
                      {procRam > 0 ? formatBytes(procRam) : '—'}
                      {totalRam > 0 ? ` / ${formatBytes(totalRam)}` : ''}
                    </span>
                  </div>
                  <div className="status-meter-track">
                    <div className="status-meter-fill" style={{ width: `${ramPct}%` }} />
                  </div>
                  <small className="view-subtitle">
                    CPU and RAM cover the server and chat. The desktop window uses additional
                    memory.
                  </small>
                  {effectivePower?.on_battery && (
                    <div className="property-row">
                      <span>Power</span>
                      <Badge tone="warn">On battery</Badge>
                    </div>
                  )}
                  {throttleStatus?.active && (
                    <div className="property-row">
                      <span>Throttling</span>
                      <Badge tone="warn">{throttleStatus.reason || 'Active'}</Badge>
                    </div>
                  )}
                </div>
              </section>
            </>
          )}

          {/* 4. Network & Quick Access */}
          {isAdmin && accessUrls.length > 0 && (
            <section className="status-section">
              <h3 className="row">
                <Wifi size={12} style={{ marginRight: 5 }} />
                <span>Network Access</span>
              </h3>
              <div className="stack" style={{ gap: 6 }}>
                {accessUrls.map((entry) => (
                  <div key={entry.url} className="status-url-row">
                    <button
                      type="button"
                      className="status-url-link"
                      title={entry.url}
                      onClick={() =>
                        void openExternalUrl(entry.url).catch((err) =>
                          notifyError(err, 'Could not open URL'),
                        )
                      }
                    >
                      <span className="status-url-label">{entry.label}</span>
                      <span className="status-url-text">{entry.url}</span>
                    </button>
                    <button
                      type="button"
                      className="icon-button"
                      style={{ width: 28, height: 28 }}
                      aria-label={`Copy ${entry.label} URL`}
                      title="Copy URL"
                      onClick={() => void handleCopyUrl(entry.url)}
                    >
                      {copiedUrl === entry.url ? <Check size={13} /> : <Copy size={13} />}
                    </button>
                  </div>
                ))}
              </div>
            </section>
          )}

          {/* 5. Watched Folders */}
          <section className="status-section">
            <h3 className="row">
              <FolderOpen size={12} style={{ marginRight: 5 }} />
              <span>Watched Folders ({folders.length})</span>
            </h3>
            {folders.length === 0 ? (
              <div className="view-subtitle">No watched folders configured.</div>
            ) : (
              <div className="stack" style={{ gap: 6 }}>
                {folders.map((folder) => (
                  <div key={folder.id} className="property-field" style={{ gap: 4 }}>
                    <div className="property-row">
                      <span className="row" style={{ gap: 6, minWidth: 0 }}>
                        <HardDrive
                          size={12}
                          style={{ flexShrink: 0, color: 'var(--text-muted)' }}
                        />
                        <span
                          style={{
                            fontWeight: 500,
                            overflow: 'hidden',
                            textOverflow: 'ellipsis',
                            whiteSpace: 'nowrap',
                          }}
                        >
                          {folder.name}
                        </span>
                      </span>
                      <Badge tone={folder.is_offline ? 'warn' : 'ok'}>
                        {folder.is_offline ? 'Offline' : `${folder.asset_count.toLocaleString()}`}
                      </Badge>
                    </div>
                    {folder.last_scanned_at_ms && (
                      <div style={{ fontSize: 11, color: 'var(--text-muted)' }}>
                        Scanned {formatRelativeTime(folder.last_scanned_at_ms)}
                      </div>
                    )}
                  </div>
                ))}
              </div>
            )}
          </section>
        </div>
      )}
    </div>
  );
};
