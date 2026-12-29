import { observeVisibility, pageHidden } from '../lib/pageVisibility';
import React, { useCallback, useEffect, useState } from 'react';
import {
  ChevronDown,
  ChevronUp,
  Cpu,
  Download,
  FileText,
  MessageSquare,
  Pause,
  Play,
  RefreshCw,
  Search,
  Sparkles,
  Trash2,
  Users,
  X,
} from 'lucide-react';
import {
  cancelAiModelDownload,
  deleteAiModel,
  downloadAiModel,
  pauseAiIndexing,
  resumeAiIndexing,
  setAiChatTier,
  setAiVisionTier,
  triggerAiReindex,
  updateAiSettings,
} from '../lib/api';
import {
  AI_FEATURE_LABELS,
  ASK_AI_CHOICES,
  SEARCH_QUALITY_CHOICES,
  TEXT_QUALITY_CHOICES,
  aiModelInfo,
  askAiCanDoubleCheck,
  askAiLabel,
  formatModelSize,
  searchQualityLabel,
  textQualityChoice,
  type AiFeature,
} from '../lib/aiCatalog';
import { formatBytes } from '../lib/format';
import { confirmAction, notifyError, notifySuccess } from '../store/feedback';
import { errorMessage, useAppStore, watchAiDashboard } from '../store/useAppStore';
import type { AiModelStatus, AiModelView, AiTier, ChatTier, OcrQuality } from '../types/api';
import { Dropdown } from './Dropdown';
import { Badge, ToggleRow } from './ui';

const IDLE_TIMEOUT_OPTIONS: ReadonlyArray<readonly [number, string]> = [
  [60, 'After 1 minute'],
  [300, 'After 5 minutes'],
  [900, 'After 15 minutes'],
  [0, 'Never'],
];

const FEATURE_ORDER: ReadonlyArray<AiFeature> = ['search', 'people', 'text', 'askAi', 'map'];

function visionModelIdForTier(tier: AiTier): string {
  switch (tier) {
    case 'tier1':
      return 'siglip2-base';
    case 'tier2':
      return 'siglip2-large';
    case 'tier3':
      return 'siglip2-so400m';
  }
}

function statusBadgeTone(status: AiModelStatus): 'ok' | 'info' | 'danger' | 'muted' {
  switch (status) {
    case 'installed':
      return 'ok';
    case 'downloading':
      return 'info';
    case 'error':
      return 'danger';
    default:
      return 'muted';
  }
}

function statusBadgeLabel(status: AiModelStatus): string {
  switch (status) {
    case 'installed':
      return 'Ready ✓';
    case 'downloading':
      return 'Downloading…';
    case 'error':
      return 'Error';
    default:
      return 'Not Installed';
  }
}

function aggregateBundleStatus(items: AiModelView[]): {
  status: AiModelStatus;
  bytesTotal: number;
  bytesDownloaded: number;
  pct: number;
} {
  if (items.length === 0) {
    return { status: 'not_installed', bytesTotal: 0, bytesDownloaded: 0, pct: 0 };
  }
  const bytesTotal = items.reduce(
    (acc, m) => acc + (m.bytes_total > 0 ? m.bytes_total : m.approx_bytes),
    0,
  );
  const bytesDownloaded = items.reduce(
    (acc, m) =>
      acc +
      (m.status === 'installed'
        ? m.bytes_total > 0
          ? m.bytes_total
          : m.approx_bytes
        : m.bytes_downloaded),
    0,
  );
  const pct = bytesTotal > 0 ? Math.min(100, Math.round((bytesDownloaded / bytesTotal) * 100)) : 0;

  if (items.every((m) => m.status === 'installed')) {
    return { status: 'installed', bytesTotal, bytesDownloaded: bytesTotal, pct: 100 };
  }
  if (items.some((m) => m.status === 'downloading')) {
    return { status: 'downloading', bytesTotal, bytesDownloaded, pct };
  }
  if (items.some((m) => m.status === 'error')) {
    return { status: 'error', bytesTotal, bytesDownloaded, pct };
  }
  return { status: 'not_installed', bytesTotal, bytesDownloaded, pct };
}

export const AiModelsPanel: React.FC<{ runtime?: import('../lib/api').RuntimeStatus }> = ({
  runtime,
}) => {
  const pausedByHost =
    runtime?.mode === 'gaming'
      ? 'Gaming'
      : runtime?.pressure
        ? 'Memory pressure'
        : runtime?.analysis_available === false
          ? 'No analysis model'
          : runtime?.throttle
            ? 'System load'
            : null;
  const aiDashboard = useAppStore((s) => s.aiDashboard);
  const refreshAiDashboard = useAppStore((s) => s.refreshAiDashboard);

  const [loading, setLoading] = useState(!aiDashboard);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [busyModelIds, setBusyModelIds] = useState<Record<string, boolean>>({});
  const [busyControl, setBusyControl] = useState<string | null>(null);
  const [showAdvanced, setShowAdvanced] = useState(false);

  const loadDashboard = useCallback(async () => {
    setLoading((prev) => (aiDashboard ? prev : true));
    setLoadError(null);
    try {
      await refreshAiDashboard();
    } catch (err) {
      setLoadError(errorMessage(err));
    } finally {
      setLoading(false);
    }
  }, [aiDashboard, refreshAiDashboard]);

  // AI progress events refresh the queue numbers only while a screen showing them is mounted.
  useEffect(() => watchAiDashboard(), []);

  useEffect(() => {
    let active = true;
    void refreshAiDashboard()
      .then(() => {
        if (active) {
          setLoading(false);
          setLoadError(null);
        }
      })
      .catch((err) => {
        if (active) {
          setLoading(false);
          setLoadError(errorMessage(err));
        }
      });
    return () => {
      active = false;
    };
  }, [refreshAiDashboard]);

  // Automatically poll dashboard while downloading models, indexing pending photos, or staging a tier upgrade.
  const anyDownloading = aiDashboard?.models.some((m) => m.status === 'downloading') ?? false;
  const activeIndexing = Boolean(
    aiDashboard &&
    !aiDashboard.state.paused &&
    !pausedByHost &&
    (aiDashboard.queue.pending_assets > 0 || aiDashboard.state.staging_vision_tier !== null),
  );
  useEffect(() => {
    if (!anyDownloading && !activeIndexing) return;
    const intervalMs = anyDownloading ? 3000 : 15000;
    let pending = false;
    const timer = window.setInterval(() => {
      if (pageHidden() || pending) return;
      pending = true;
      void refreshAiDashboard()
        .catch(() => {})
        .finally(() => {
          pending = false;
        });
    }, intervalMs);
    const onVisibilityChange = () => {
      if (!pageHidden()) void refreshAiDashboard().catch(() => {});
    };
    const stopObserving = observeVisibility(onVisibilityChange);
    return () => {
      window.clearInterval(timer);
      stopObserving();
    };
  }, [activeIndexing, anyDownloading, refreshAiDashboard]);

  const setModelBusy = (id: string, busy: boolean) => {
    setBusyModelIds((prev) => ({ ...prev, [id]: busy }));
  };

  const handleDownloadModel = async (id: string, name: string) => {
    setModelBusy(id, true);
    try {
      await downloadAiModel(id);
      await refreshAiDashboard();
      notifySuccess(`Downloading ${name}…`);
    } catch (err) {
      notifyError(err, `Could not download ${name}`);
    } finally {
      setModelBusy(id, false);
    }
  };

  const handleDownloadBundle = async (ids: string[], label: string) => {
    setBusyControl(`bundle-${label}`);
    try {
      for (const id of ids) {
        const model = aiDashboard?.models.find((m) => m.id === id);
        if (!model || model.status === 'not_installed' || model.status === 'error') {
          await downloadAiModel(id);
        }
      }
      await refreshAiDashboard();
      notifySuccess(`Started downloading ${label}`);
    } catch (err) {
      notifyError(err, `Could not download ${label}`);
    } finally {
      setBusyControl(null);
    }
  };

  const handleCancelModel = async (id: string, name: string) => {
    setModelBusy(id, true);
    try {
      await cancelAiModelDownload(id);
      await refreshAiDashboard();
      notifySuccess(`Cancelled download for ${name}`);
    } catch (err) {
      notifyError(err, `Could not cancel ${name}`);
    } finally {
      setModelBusy(id, false);
    }
  };

  const handleDeleteModel = async (id: string, name: string) => {
    const confirmed = await confirmAction(
      `Remove ${name}?`,
      'Remove Model',
      'This deletes the downloaded model weights from disk. You can re-download them anytime.',
    );
    if (!confirmed) return;
    setModelBusy(id, true);
    try {
      await deleteAiModel(id);
      await refreshAiDashboard();
      notifySuccess(`Removed ${name}`);
    } catch (err) {
      notifyError(err, `Could not delete ${name}`);
    } finally {
      setModelBusy(id, false);
    }
  };

  const handleSetTier = async (tier: AiTier) => {
    const currentEffectiveTier =
      aiDashboard?.state.staging_vision_tier ?? aiDashboard?.state.active_vision_tier;
    if (!aiDashboard || currentEffectiveTier === tier) return;
    setBusyControl('tier');
    try {
      await setAiVisionTier(tier);
      await refreshAiDashboard();
      notifySuccess(`Smart Search set to ${searchQualityLabel(tier)}`);
    } catch (err) {
      notifyError(err, 'Could not change search quality tier');
    } finally {
      setBusyControl(null);
    }
  };

  const handleSetChatTier = async (tier: ChatTier, vlmRerankEnabled?: boolean) => {
    if (!aiDashboard) return;
    // Choices that can look at photos ("Smarter", "Best") turn the visual double-check on by
    // default unless it is explicitly toggled off.
    const nextVlm = vlmRerankEnabled !== undefined ? vlmRerankEnabled : askAiCanDoubleCheck(tier);
    setBusyControl('chat-tier');
    try {
      await setAiChatTier({ tier, vlm_rerank_enabled: nextVlm });
      await refreshAiDashboard();
      notifySuccess(`Ask AI set to ${askAiLabel(tier)}`);
    } catch (err) {
      notifyError(err, 'Could not update Ask AI mode');
    } finally {
      setBusyControl(null);
    }
  };

  const handleSetOcrQuality = async (quality: OcrQuality) => {
    if (!aiDashboard || (aiDashboard.state.ocr_quality ?? 'standard') === quality) return;
    setBusyControl('ocr-quality');
    try {
      await updateAiSettings({ ocr_quality: quality });
      await refreshAiDashboard();
      notifySuccess(`Text in Photos set to ${textQualityChoice(quality).label}`);
    } catch (err) {
      notifyError(err, 'Could not change Text in Photos quality');
    } finally {
      setBusyControl(null);
    }
  };

  const handleTogglePause = async () => {
    if (!aiDashboard) return;
    setBusyControl('pause');
    try {
      if (aiDashboard.state.paused) {
        await resumeAiIndexing();
        notifySuccess('Resumed photo analysis');
      } else {
        await pauseAiIndexing();
        notifySuccess('Paused photo analysis');
      }
      await refreshAiDashboard();
    } catch (err) {
      notifyError(err, 'Could not update indexing state');
    } finally {
      setBusyControl(null);
    }
  };

  const handleReindex = async (scope: 'missing' | 'all') => {
    setBusyControl(`reindex-${scope}`);
    try {
      await triggerAiReindex(scope);
      await refreshAiDashboard();
      notifySuccess(
        scope === 'all' ? 'Queued full library re-analysis' : 'Queued analysis for pending photos',
      );
    } catch (err) {
      notifyError(err, 'Could not queue AI analysis');
    } finally {
      setBusyControl(null);
    }
  };

  const handleIdleUnloadChange = async (idleUnloadSecs: number) => {
    setBusyControl('idle');
    try {
      await updateAiSettings({ idle_unload_secs: idleUnloadSecs });
      await refreshAiDashboard();
      notifySuccess('Updated when AI frees memory');
    } catch (err) {
      notifyError(err, 'Could not update AI settings');
    } finally {
      setBusyControl(null);
    }
  };

  if (loading && !aiDashboard) {
    return (
      <div className="card card-body view-loading" role="status">
        Loading AI features…
      </div>
    );
  }

  if (loadError && !aiDashboard) {
    return (
      <div className="error-banner error-banner-dismissible" role="alert">
        <span>{loadError}</span>
        <button type="button" className="button" onClick={() => void loadDashboard()}>
          Retry
        </button>
      </div>
    );
  }

  if (!aiDashboard) return null;

  const { ort_available, ort_ep, hardware, state, models, queue } = aiDashboard;
  const activeVisionTier = state.staging_vision_tier ?? state.active_vision_tier;
  const activeVisionModelId = visionModelIdForTier(activeVisionTier);
  const activeChatTier: ChatTier = state.active_chat_tier ?? 'tier0';
  const vlmRerankEnabled = Boolean(state.vlm_rerank_enabled);
  const activeOcrQuality: OcrQuality = state.ocr_quality ?? 'standard';
  const ocrModelIds: string[] = [...textQualityChoice(activeOcrQuality).modelIds];

  const totalAssets = queue.indexed_assets + queue.pending_assets;
  const indexedPct =
    totalAssets > 0 ? Math.min(100, Math.round((queue.indexed_assets / totalAssets) * 100)) : 100;

  const stagingTotal = Math.max(1, totalAssets);
  const stagingDone = Math.max(0, stagingTotal - queue.staging_remaining);
  const stagingPct = Math.min(100, Math.round((stagingDone / stagingTotal) * 100));

  const visionModels = models.filter((m) => m.id === activeVisionModelId);
  const faceModels = models.filter((m) => m.id === 'yunet' || m.id === 'auraface-v1');
  const ocrModels = models.filter((m) => ocrModelIds.includes(m.id));
  const essentialIds = [activeVisionModelId, 'yunet', 'auraface-v1', ...ocrModelIds];
  const essentialModels = models.filter((m) => essentialIds.includes(m.id));

  const visionStatus = aggregateBundleStatus(visionModels);
  const faceStatus = aggregateBundleStatus(faceModels);
  const ocrStatus = aggregateBundleStatus(ocrModels);
  const essentialStatus = aggregateBundleStatus(essentialModels);

  const selectedChatPreset =
    ASK_AI_CHOICES.find((p) => p.tier === activeChatTier) ?? ASK_AI_CHOICES[0];
  const inUseModelIds = new Set<string>([
    visionModelIdForTier(state.active_vision_tier),
    ...(state.staging_vision_tier ? [visionModelIdForTier(state.staging_vision_tier)] : []),
    'yunet',
    'auraface-v1',
    ...ocrModelIds,
    ...(selectedChatPreset.modelId ? [selectedChatPreset.modelId] : []),
  ]);
  const modelsByFeature = FEATURE_ORDER.map((feature) => ({
    feature,
    items: models
      .map((m) => ({ model: m, info: aiModelInfo(m.id, m.name) }))
      .filter((entry) => entry.info.feature === feature),
  })).filter((group) => group.items.length > 0);
  const activeChatModel = selectedChatPreset.modelId
    ? (models.find((m) => m.id === selectedChatPreset.modelId) ?? null)
    : null;

  return (
    <div className="ai-dashboard">
      {/* 1. Simple Top Overview & One-Click Setup Banner */}
      <div className="ai-simple-hero">
        <div className="row" style={{ justifyContent: 'space-between', flexWrap: 'wrap', gap: 12 }}>
          <div>
            <div className="row" style={{ gap: 8 }}>
              <Sparkles size={15} />
              <strong style={{ fontSize: 14 }}>Smart Library Analysis</strong>
              <Badge
                tone={
                  state.paused || pausedByHost
                    ? 'warn'
                    : essentialStatus.status === 'installed'
                      ? 'ok'
                      : essentialStatus.status === 'downloading'
                        ? 'info'
                        : 'muted'
                }
              >
                {pausedByHost ??
                  (state.paused
                    ? 'Paused'
                    : essentialStatus.status === 'installed'
                      ? queue.pending_assets === 0
                        ? 'Up to Date ✓'
                        : `Analyzing (${indexedPct}%)`
                      : essentialStatus.status === 'downloading'
                        ? `Downloading Models (${essentialStatus.pct}%)`
                        : 'Setup Needed')}
              </Badge>
            </div>
            <div className="view-subtitle" style={{ marginTop: 4 }}>
              {totalAssets === 0
                ? 'Add photos to begin automatic on-device search, face grouping, and text recognition.'
                : `${queue.indexed_assets.toLocaleString()} of ${totalAssets.toLocaleString()} photos analyzed (${queue.pending_assets.toLocaleString()} remaining)`}
            </div>
          </div>

          <div className="row" style={{ flexWrap: 'wrap', gap: 8 }}>
            {essentialStatus.status !== 'installed' && (
              <button
                type="button"
                className="button button-primary"
                disabled={
                  busyControl === 'bundle-Recommended AI Models' ||
                  essentialStatus.status === 'downloading'
                }
                onClick={() => void handleDownloadBundle(essentialIds, 'Recommended AI Models')}
              >
                <Download size={14} />
                <span>
                  {essentialStatus.status === 'downloading'
                    ? `Downloading (${essentialStatus.pct}%)…`
                    : 'Download Recommended AI Models'}
                </span>
              </button>
            )}

            <button
              type="button"
              className="button"
              disabled={busyControl === 'pause'}
              onClick={() => void handleTogglePause()}
            >
              {state.paused ? <Play size={13} /> : <Pause size={13} />}
              <span>{state.paused ? 'Resume Indexing' : 'Pause Indexing'}</span>
            </button>
          </div>
        </div>

        {(totalAssets > 0 || essentialStatus.status === 'downloading') && (
          <div
            className="ai-model-progress"
            role="progressbar"
            aria-label="Overall AI progress"
            aria-valuenow={
              essentialStatus.status === 'downloading' ? essentialStatus.pct : indexedPct
            }
            aria-valuemin={0}
            aria-valuemax={100}
          >
            <div
              style={{
                width: `${essentialStatus.status === 'downloading' ? essentialStatus.pct : indexedPct}%`,
              }}
            />
          </div>
        )}
      </div>

      {/* 2. Simple 4-Feature Cards for Non-Technical Users */}
      <div className="ai-feature-grid">
        {/* Card A: Smart Photo Search & Auto-Tags */}
        <div className="ai-feature-card">
          <div
            className="row"
            style={{ justifyContent: 'space-between', alignItems: 'flex-start', gap: 8 }}
          >
            <div className="row" style={{ gap: 8 }}>
              <Search size={15} />
              <strong style={{ fontSize: 13 }}>Smart Search &amp; Auto-Tags</strong>
            </div>
            <Badge tone={statusBadgeTone(visionStatus.status)}>
              {statusBadgeLabel(visionStatus.status)}
            </Badge>
          </div>
          <p className="view-subtitle" style={{ margin: 0 }}>
            Search photos by what&rsquo;s in them.
          </p>

          <div className="preset-pill-grid">
            {SEARCH_QUALITY_CHOICES.map((preset) => {
              const active = activeVisionTier === preset.tier;
              return (
                <button
                  key={preset.tier}
                  type="button"
                  className={`preset-choice-card ${active ? 'is-selected' : ''}`}
                  aria-pressed={active}
                  disabled={busyControl !== null}
                  onClick={() => void handleSetTier(preset.tier)}
                >
                  <div className="row" style={{ justifyContent: 'space-between', width: '100%' }}>
                    <strong>{preset.label}</strong>
                    {hardware.recommended_vision_tier === preset.tier && (
                      <Badge tone="info">Suggested for this PC</Badge>
                    )}
                  </div>
                  <span className="preset-choice-summary">{preset.summary}</span>
                  <span className="view-subtitle" style={{ marginTop: 2 }}>
                    {preset.requirements}
                  </span>
                </button>
              );
            })}
          </div>

          {visionStatus.status === 'downloading' && (
            <div className="ai-model-progress">
              <div style={{ width: `${visionStatus.pct}%` }} />
            </div>
          )}

          {(visionStatus.status === 'not_installed' || visionStatus.status === 'error') && (
            <div
              className="row"
              style={{ justifyContent: 'space-between', flexWrap: 'wrap', gap: 8, paddingTop: 4 }}
            >
              <span className="view-subtitle" style={{ marginTop: 0 }}>
                Download required ({formatModelSize(visionStatus.bytesTotal)})
              </span>
              <button
                type="button"
                className="button button-primary"
                disabled={Boolean(busyModelIds[activeVisionModelId])}
                onClick={() => void handleDownloadModel(activeVisionModelId, 'Smart Search')}
              >
                <Download size={13} />
                <span>Install Search Model</span>
              </button>
            </div>
          )}
        </div>

        {/* Card B: People & Face Grouping */}
        <div className="ai-feature-card">
          <div
            className="row"
            style={{ justifyContent: 'space-between', alignItems: 'flex-start', gap: 8 }}
          >
            <div className="row" style={{ gap: 8 }}>
              <Users size={15} />
              <strong style={{ fontSize: 13 }}>People &amp; Face Grouping</strong>
            </div>
            <Badge tone={statusBadgeTone(faceStatus.status)}>
              {statusBadgeLabel(faceStatus.status)}
            </Badge>
          </div>
          <p className="view-subtitle" style={{ margin: 0 }}>
            Groups faces into People.
          </p>

          {faceStatus.status === 'downloading' && (
            <div className="stack" style={{ gap: 4 }}>
              <div className="row" style={{ justifyContent: 'space-between', fontSize: 11 }}>
                <span>
                  {formatModelSize(faceStatus.bytesDownloaded)} /{' '}
                  {formatModelSize(faceStatus.bytesTotal)}
                </span>
                <span>{faceStatus.pct}%</span>
              </div>
              <div className="ai-model-progress">
                <div style={{ width: `${faceStatus.pct}%` }} />
              </div>
            </div>
          )}

          <div
            className="row"
            style={{
              justifyContent: 'space-between',
              flexWrap: 'wrap',
              gap: 8,
              marginTop: 'auto',
              paddingTop: 4,
            }}
          >
            <span className="view-subtitle" style={{ marginTop: 0 }}>
              {faceStatus.status === 'installed'
                ? 'Face detector & recognizer installed'
                : `Download size: ${formatModelSize(faceStatus.bytesTotal)}`}
            </span>
            {(faceStatus.status === 'not_installed' || faceStatus.status === 'error') && (
              <button
                type="button"
                className="button button-primary"
                disabled={busyControl === 'bundle-Face Grouping'}
                onClick={() => void handleDownloadBundle(['yunet', 'auraface-v1'], 'Face Grouping')}
              >
                <Download size={13} />
                <span>Install Face Models</span>
              </button>
            )}
          </div>
        </div>

        {/* Card C: Text in Photos (OCR) */}
        <div className="ai-feature-card">
          <div
            className="row"
            style={{ justifyContent: 'space-between', alignItems: 'flex-start', gap: 8 }}
          >
            <div className="row" style={{ gap: 8 }}>
              <FileText size={15} />
              <strong style={{ fontSize: 13 }}>Text in Photos (OCR)</strong>
            </div>
            <Badge tone={statusBadgeTone(ocrStatus.status)}>
              {statusBadgeLabel(ocrStatus.status)}
            </Badge>
          </div>
          <p className="view-subtitle" style={{ margin: 0 }}>
            Search words inside photos.
          </p>

          <div className="preset-pill-grid">
            {TEXT_QUALITY_CHOICES.map((choice) => {
              const active = activeOcrQuality === choice.quality;
              return (
                <button
                  key={choice.quality}
                  type="button"
                  className={`preset-choice-card ${active ? 'is-selected' : ''}`}
                  aria-pressed={active}
                  disabled={busyControl !== null}
                  onClick={() => void handleSetOcrQuality(choice.quality)}
                >
                  <div className="row" style={{ justifyContent: 'space-between', width: '100%' }}>
                    <strong>{choice.label}</strong>
                  </div>
                  <span className="preset-choice-summary">{choice.summary}</span>
                  <span className="view-subtitle" style={{ marginTop: 2 }}>
                    {choice.requirements}
                  </span>
                </button>
              );
            })}
          </div>

          {ocrStatus.status === 'downloading' && (
            <div className="stack" style={{ gap: 4 }}>
              <div className="row" style={{ justifyContent: 'space-between', fontSize: 11 }}>
                <span>
                  {formatModelSize(ocrStatus.bytesDownloaded)} /{' '}
                  {formatModelSize(ocrStatus.bytesTotal)}
                </span>
                <span>{ocrStatus.pct}%</span>
              </div>
              <div className="ai-model-progress">
                <div style={{ width: `${ocrStatus.pct}%` }} />
              </div>
            </div>
          )}

          <div
            className="row"
            style={{
              justifyContent: 'space-between',
              flexWrap: 'wrap',
              gap: 8,
              marginTop: 'auto',
              paddingTop: 4,
            }}
          >
            <span className="view-subtitle" style={{ marginTop: 0 }}>
              {ocrStatus.status === 'installed'
                ? 'Text detector & reader installed'
                : `Download size: ${formatModelSize(ocrStatus.bytesTotal)}`}
            </span>
            {(ocrStatus.status === 'not_installed' || ocrStatus.status === 'error') && (
              <button
                type="button"
                className="button button-primary"
                disabled={busyControl === 'bundle-Text Recognition'}
                onClick={() => void handleDownloadBundle(ocrModelIds, 'Text Recognition')}
              >
                <Download size={13} />
                <span>Install Text Models</span>
              </button>
            )}
          </div>
        </div>

        {/* Card D: Ask AI Chat Assistant */}
        <div className="ai-feature-card">
          <div
            className="row"
            style={{ justifyContent: 'space-between', alignItems: 'flex-start', gap: 8 }}
          >
            <div className="row" style={{ gap: 8 }}>
              <MessageSquare size={15} />
              <strong style={{ fontSize: 13 }}>Ask AI Assistant</strong>
            </div>
            <Badge tone={!activeChatModel ? 'ok' : statusBadgeTone(activeChatModel.status)}>
              {!activeChatModel ? 'Ready ✓' : statusBadgeLabel(activeChatModel.status)}
            </Badge>
          </div>
          <p className="view-subtitle" style={{ margin: 0 }}>
            Ask for photos in your own words.
          </p>

          <div className="preset-pill-grid">
            {ASK_AI_CHOICES.map((preset) => {
              const active = activeChatTier === preset.tier;
              return (
                <button
                  key={preset.tier}
                  type="button"
                  className={`preset-choice-card ${active ? 'is-selected' : ''}`}
                  aria-pressed={active}
                  disabled={busyControl !== null}
                  onClick={() => {
                    if (preset.tier !== activeChatTier) {
                      void handleSetChatTier(preset.tier);
                    }
                  }}
                >
                  <div className="row" style={{ justifyContent: 'space-between', width: '100%' }}>
                    <strong>{preset.label}</strong>
                    {hardware.recommended_chat_tier === preset.tier && (
                      <Badge tone="info">Suggested for this PC</Badge>
                    )}
                  </div>
                  <span className="preset-choice-summary">{preset.summary}</span>
                  <span className="view-subtitle" style={{ marginTop: 2 }}>
                    {preset.requirements}
                  </span>
                </button>
              );
            })}
          </div>

          {activeChatModel &&
            activeChatModel.status === 'downloading' &&
            (() => {
              const denom = Math.max(
                1,
                activeChatModel.bytes_total || activeChatModel.approx_bytes,
              );
              const pct = Math.min(
                100,
                Math.max(0, Math.round((activeChatModel.bytes_downloaded / denom) * 100)),
              );
              return (
                <div style={{ paddingTop: 4 }}>
                  <div className="row" style={{ justifyContent: 'space-between', marginBottom: 4 }}>
                    <span className="view-subtitle" style={{ marginTop: 0 }}>
                      Downloading {activeChatModel.name}…
                    </span>
                    <span style={{ fontSize: 11, color: 'var(--text-secondary)' }}>{pct}%</span>
                  </div>
                  <div className="ai-model-progress">
                    <div style={{ width: `${Math.max(4, pct)}%` }} />
                  </div>
                </div>
              );
            })()}

          {activeChatModel &&
            (activeChatModel.status === 'not_installed' || activeChatModel.status === 'error') && (
              <div className="stack" style={{ gap: 6, paddingTop: 4 }}>
                {activeChatModel.status === 'error' && activeChatModel.error_message && (
                  <div
                    className="error-banner"
                    role="alert"
                    style={{ padding: '6px 10px', fontSize: 11 }}
                  >
                    {activeChatModel.error_message}
                  </div>
                )}
                <div
                  className="row"
                  style={{ justifyContent: 'space-between', flexWrap: 'wrap', gap: 8 }}
                >
                  <span className="view-subtitle" style={{ marginTop: 0 }}>
                    Model download required ({formatModelSize(activeChatModel.approx_bytes)})
                  </span>
                  <button
                    type="button"
                    className="button button-primary"
                    disabled={Boolean(busyModelIds[activeChatModel.id])}
                    onClick={() =>
                      void handleDownloadModel(activeChatModel.id, activeChatModel.name)
                    }
                  >
                    <Download size={13} />
                    <span>Install Ask AI</span>
                  </button>
                </div>
              </div>
            )}
        </div>
      </div>

      {/* 3. Every AI download, grouped by feature, plus maintenance options */}
      <div className="advanced-accordion">
        <button
          type="button"
          className="advanced-accordion-trigger"
          aria-expanded={showAdvanced}
          onClick={() => setShowAdvanced((v) => !v)}
        >
          <span>{showAdvanced ? 'Hide all AI downloads' : 'Show all AI downloads & options'}</span>
          {showAdvanced ? <ChevronUp size={14} /> : <ChevronDown size={14} />}
        </button>

        <div
          className={`advanced-accordion-body ${showAdvanced ? 'is-open' : ''}`}
          inert={!showAdvanced}
        >
          <div className="stack" style={{ gap: 12, paddingTop: 12 }}>
            <div className="ai-hardware-banner">
              <div className="row" style={{ flexWrap: 'wrap', gap: 8 }}>
                <Cpu size={15} />
                <span>
                  This computer has {formatBytes(hardware.total_ram_bytes)} of memory (
                  {hardware.cpu_cores} cores). Suggested: Smart Search{' '}
                  <strong>{searchQualityLabel(hardware.recommended_vision_tier)}</strong>, Ask AI{' '}
                  <strong>{askAiLabel(hardware.recommended_chat_tier)}</strong>.
                </span>
              </div>
              <span
                className={`ai-ep-badge ${ort_available ? 'is-available' : 'is-unavailable'}`}
                data-testid="ai-ep-badge"
                title="AI engine and hardware acceleration in use"
              >
                {ort_available ? ort_ep : 'AI engine not loaded'}
              </span>
            </div>

            {state.staging_vision_tier && (
              <div className="stack" style={{ gap: 6 }}>
                <div className="row" style={{ justifyContent: 'space-between', fontSize: 12 }}>
                  <span>
                    Upgrading Smart Search to {searchQualityLabel(state.staging_vision_tier)}.
                    Search keeps using {searchQualityLabel(state.active_vision_tier)} until it
                    finishes.
                  </span>
                  <span className="property-value">
                    {queue.staging_remaining.toLocaleString()} left ({stagingPct}%)
                  </span>
                </div>
                <div
                  className="ai-model-progress"
                  role="progressbar"
                  aria-label="Smart Search upgrade progress"
                  aria-valuenow={stagingPct}
                  aria-valuemin={0}
                  aria-valuemax={100}
                >
                  <div style={{ width: `${stagingPct}%` }} />
                </div>
              </div>
            )}

            {modelsByFeature.map(({ feature, items }) => (
              <div key={feature} className="stack" style={{ gap: 6 }}>
                <div className="workspace-label">{AI_FEATURE_LABELS[feature]}</div>
                {items.map(({ model, info }) => {
                  const isBusy = Boolean(busyModelIds[model.id]);
                  const totalBytes = model.bytes_total > 0 ? model.bytes_total : model.approx_bytes;
                  const pct =
                    totalBytes > 0
                      ? Math.min(100, Math.round((model.bytes_downloaded / totalBytes) * 100))
                      : 0;
                  const inUse = inUseModelIds.has(model.id);

                  return (
                    <div key={model.id} className="ai-model-card" data-model-id={model.id}>
                      <div
                        className="row"
                        style={{ justifyContent: 'space-between', flexWrap: 'wrap', gap: 8 }}
                      >
                        <div className="stack" style={{ gap: 2, minWidth: 0, flex: 1 }}>
                          <div className="row" style={{ flexWrap: 'wrap', gap: 8 }}>
                            <strong style={{ fontSize: 13 }}>{info.title}</strong>
                            <Badge tone={statusBadgeTone(model.status)}>
                              {statusBadgeLabel(model.status)}
                            </Badge>
                            {inUse && (
                              <Badge tone={model.status === 'installed' ? 'info' : 'warn'}>
                                {model.status === 'installed' ? 'In use' : 'Needed'}
                              </Badge>
                            )}
                          </div>
                          {info.purpose && (
                            <span className="view-subtitle" style={{ marginTop: 0 }}>
                              {info.purpose}
                            </span>
                          )}
                          <span className="ai-model-technical-name">{model.name}</span>
                        </div>

                        <div className="row" style={{ gap: 8 }}>
                          <span className="property-value">
                            {formatModelSize(model.approx_bytes)}
                          </span>

                          {(model.status === 'not_installed' || model.status === 'error') && (
                            <button
                              type="button"
                              className="button button-primary"
                              disabled={isBusy}
                              onClick={() => void handleDownloadModel(model.id, info.title)}
                            >
                              <Download size={13} />
                              <span>Download</span>
                            </button>
                          )}

                          {model.status === 'downloading' && (
                            <button
                              type="button"
                              className="button"
                              disabled={isBusy}
                              onClick={() => void handleCancelModel(model.id, info.title)}
                            >
                              <X size={13} />
                              <span>Cancel</span>
                            </button>
                          )}

                          {model.status === 'installed' && model.bundled && (
                            <span style={{ fontSize: 12, color: 'var(--text-secondary)' }}>
                              Included with the app
                            </span>
                          )}

                          {model.status === 'installed' && !model.bundled && (
                            <button
                              type="button"
                              className="button button-danger-quiet"
                              disabled={isBusy}
                              onClick={() => void handleDeleteModel(model.id, info.title)}
                            >
                              <Trash2 size={13} />
                              <span>Delete</span>
                            </button>
                          )}
                        </div>
                      </div>

                      {model.status === 'downloading' && (
                        <div className="stack" style={{ gap: 4 }}>
                          <div
                            className="row"
                            style={{ justifyContent: 'space-between', fontSize: 11 }}
                          >
                            <span>
                              {formatModelSize(model.bytes_downloaded)} /{' '}
                              {formatModelSize(totalBytes)}
                            </span>
                            <span className="property-value">{pct}%</span>
                          </div>
                          <div
                            className="ai-model-progress"
                            role="progressbar"
                            aria-label={`${info.title} download progress`}
                            aria-valuenow={pct}
                            aria-valuemin={0}
                            aria-valuemax={100}
                          >
                            <div style={{ width: `${pct}%` }} />
                          </div>
                        </div>
                      )}

                      {model.status === 'error' && model.error_message && (
                        <div className="error-banner" role="alert" style={{ marginBottom: 0 }}>
                          {model.error_message}
                        </div>
                      )}
                    </div>
                  );
                })}
              </div>
            ))}

            <div className="ai-tier-bar">
              <ToggleRow
                label="Double-check Ask AI results by looking at photos"
                description="Checks the top matches before answering. This can take minutes on a CPU. Choose “Show results now” in chat to skip a check."
                checked={vlmRerankEnabled}
                disabled={!askAiCanDoubleCheck(activeChatTier) || busyControl === 'chat-tier'}
                onChange={(next) => void handleSetChatTier(activeChatTier, next)}
              />

              <div
                className="row"
                style={{
                  justifyContent: 'space-between',
                  flexWrap: 'wrap',
                  gap: 10,
                  paddingTop: 8,
                  borderTop: '1px solid var(--border-subtle)',
                }}
              >
                <div className="row" style={{ flexWrap: 'wrap', gap: 8 }}>
                  <button
                    type="button"
                    className="button"
                    title="Analyze photos that were skipped or added since the last run"
                    disabled={busyControl === 'reindex-missing'}
                    onClick={() => void handleReindex('missing')}
                  >
                    <RefreshCw size={13} />
                    <span>Analyze missed photos</span>
                  </button>

                  <button
                    type="button"
                    className="button button-quiet"
                    title="Start over and analyze every photo again"
                    disabled={busyControl === 'reindex-all'}
                    onClick={() => void handleReindex('all')}
                  >
                    <span>Re-analyze everything</span>
                  </button>
                </div>

                <div className="row" style={{ gap: 8, fontSize: 12 }}>
                  <span className="workspace-label">Free analysis memory when idle</span>
                  <Dropdown
                    label="Free analysis memory when idle"
                    value={state.idle_unload_secs}
                    disabled={busyControl === 'idle'}
                    options={IDLE_TIMEOUT_OPTIONS}
                    onChange={(secs) => void handleIdleUnloadChange(secs)}
                  />
                </div>
              </div>
            </div>
          </div>
        </div>
      </div>
    </div>
  );
};
