import { withDeadline } from '../lib/connection';
import { observeVisibility, pageHidden } from '../lib/pageVisibility';
import { useEffect, useState } from 'react';
import { askAiLabel } from '../lib/aiCatalog';
import { Gamepad2, Power } from 'lucide-react';
import {
  aiChangeUnconfirmed,
  ApiClientError,
  checkLibraryHealth,
  type LibraryHealth,
  getEngineProgress,
  type EngineProgress,
  getRuntime,
  setResources,
  unloadAi,
  type ResourcePolicy,
  type RuntimeStatus,
} from '../lib/api';

const eventName = 'tp-runtime-change';

// Undefined while opening, null if we have no reading yet. Preserve the last
// policy on a failed refresh so Unload stays available during an outage.
type RuntimeSnapshot = RuntimeStatus & { reviewId?: string; stale?: boolean };

export function useRuntime(working = false, details = false, activeRequest?: () => string | null) {
  const [status, setStatus] = useState<RuntimeSnapshot | null>();
  useEffect(() => {
    let timer = 0;
    let pending: AbortController | undefined;
    const refresh = async () => {
      window.clearTimeout(timer);
      pending?.abort();
      pending = undefined;
      if (pageHidden()) return;
      const controller = new AbortController();
      pending = controller;
      const requestId = working ? activeRequest?.() : null;
      const data = await withDeadline(
        (signal) => getRuntime(details, signal, requestId),
        10_000,
        'AI status took too long.',
        controller,
      ).catch(() => undefined);
      // A deadline must resume polling. A newer read, hiding the window or
      // unmounting the view owns the next refresh and cancels this one.
      if (pending !== controller) return;
      pending = undefined;
      if (data?.phase) {
        const next = requestId && data.reviewing ? { ...data, reviewId: requestId } : data;
        setStatus((prev) =>
          !details && JSON.stringify(prev) === JSON.stringify(next) ? prev : next,
        );
      } else {
        setStatus((prev) =>
          prev && !prev.stale ? { ...prev, stale: true, reviewId: undefined } : (prev ?? null),
        );
      }
      timer = window.setTimeout(refresh, working || data?.busy ? 1500 : data?.phase ? 10000 : 5000);
    };
    void refresh();
    const stopObserving = observeVisibility(refresh);
    window.addEventListener(eventName, refresh);
    return () => {
      pending?.abort();
      pending = undefined;
      window.clearTimeout(timer);
      stopObserving();
      window.removeEventListener(eventName, refresh);
    };
  }, [working, details, activeRequest]);
  return status;
}

const size = (v?: number) =>
  v == null
    ? '—'
    : v < 1073741824
      ? `${Math.round(v / 1048576)} MiB`
      : `${(v / 1073741824).toFixed(1)} GiB`;
export function runtimeLabel(status: RuntimeSnapshot | null) {
  if (!status || status.stale) return 'AI status unavailable · retrying…';
  if (status.mode === 'gaming')
    return status.automatic ? 'Automatic Gaming · Basic search' : 'Gaming · Basic search';
  if (status.pressure && !status.busy) return 'Low memory · Basic search';
  if (status.memory_limited && !status.busy)
    return 'Basic search · Too little free memory for this model';
  if (status.reviewing) return 'Checking top matches…';
  if (status.phase === 'ready') return status.cpu_only ? 'Ready · CPU' : 'Ready · GPU requested';
  if (status.phase === 'fallback' && status.retry_after_secs)
    return `Basic · model paused for ${status.retry_after_secs}s`;
  if (status.phase === 'fallback') return 'Using Basic · model fallback';
  if (status.phase === 'basic') return 'Basic · no chat model';
  if (status.phase === 'unloaded') return 'Model loads when needed';
  return status.phase === 'loading' ? 'Loading model…' : 'Working…';
}

export function ResourceControls({
  variant = 'settings',
  status,
  onError,
}: {
  onError?: (message: string) => void;
  variant?: 'chat' | 'tray' | 'status' | 'settings' | 'hint';
  status: RuntimeSnapshot | null | undefined;
}) {
  const [pendingAction, setPendingAction] = useState<'save' | 'release' | null>(null);
  const busy = pendingAction !== null;
  const [error, setInlineError] = useState('');
  const setError = onError ?? setInlineError;
  const [uncertain, setUncertain] = useState<{
    previous: RuntimeSnapshot;
    change: Partial<ResourcePolicy>;
  }>();
  const p = status?.policy;
  useEffect(() => {
    // A later reading can confirm saved settings even if the POST response
    // was lost. Never infer that a one-time unload succeeded from a policy.
    if (!uncertain || !status || status === uncertain.previous || status.stale || !p) return;
    const { change } = uncertain;
    if (change.mode && (status.mode !== change.mode || status.automatic)) return;
    const keys = Object.keys(change) as (keyof ResourcePolicy)[];
    if (!keys.every((key) => JSON.stringify(p[key]) === JSON.stringify(change[key]))) return;
    setError('');
    setUncertain(undefined);
  }, [p, setError, status, uncertain]);
  if (status === null && variant !== 'chat' && variant !== 'hint') {
    return <span role="status">{runtimeLabel(status)}</span>;
  }
  if (!status || !p) return null;
  const gaming = status.mode === 'gaming';
  const resumeMode = status.automatic && p.mode !== 'gaming' ? p.mode : 'balanced';
  const action = async (patch?: Partial<ResourcePolicy>) => {
    setPendingAction(patch ? 'save' : 'release');
    setError('');
    setUncertain(undefined);
    try {
      if (patch) await setResources(patch);
      else await unloadAi();
    } catch (err) {
      if (err instanceof ApiClientError) {
        setError(err.message);
      } else {
        setError(aiChangeUnconfirmed);
        if (patch) setUncertain({ previous: status, change: patch });
      }
    } finally {
      setPendingAction(null);
      // The server can finish a change after a lost acknowledgement.
      window.dispatchEvent(new Event(eventName));
    }
  };
  const preset = (mode: ResourcePolicy['mode']) => void action({ mode });
  const lighter =
    !status.stale &&
    status.memory_limited &&
    !gaming &&
    !status.pressure &&
    status.lighter_layers != null &&
    !status.busy ? (
      <button
        type="button"
        className="button"
        style={{ alignSelf: 'start', whiteSpace: 'normal' }}
        disabled={busy}
        title="Save these settings for local chat. Replies may be slower."
        onClick={() => void action({ gpu_layers: status.lighter_layers, context: 4096 })}
      >
        {status.lighter_layers === p.gpu_layers
          ? 'Use 4,096 tokens'
          : `Use ${status.lighter_layers} GPU layers and 4,096 tokens`}
      </button>
    ) : null;
  if (variant === 'hint') {
    return lighter ? (
      <div className="runtime-fit">
        {lighter}
        {error && <span role="alert">{error}</span>}
      </div>
    ) : null;
  }
  const controls = (
    <>
      {variant !== 'settings' && (
        <button
          type="button"
          disabled={busy}
          className="button"
          aria-pressed={gaming}
          aria-label={gaming ? 'Exit gaming' : 'Gaming'}
          title={
            gaming
              ? `Resume ${resumeMode} mode`
              : 'Stop AI chat, suspend analysis and use Basic search'
          }
          onClick={() => preset(gaming ? resumeMode : 'gaming')}
        >
          <Gamepad2 size={14} />
          <span>{pendingAction === 'save' ? 'Saving…' : gaming ? 'Exit gaming' : 'Gaming'}</span>
        </button>
      )}
      <button
        type="button"
        disabled={busy}
        className="button"
        title="Stop active AI chat and release model memory. Indexing may load models again."
        aria-label="Unload AI now"
        onClick={() => void action()}
      >
        <Power size={14} />
        <span>{pendingAction === 'release' ? 'Releasing…' : 'Unload AI'}</span>
      </button>
      {error && <span role="alert">{error}</span>}
    </>
  );
  if (variant === 'chat') return controls;
  if (variant === 'tray')
    return (
      <div className="tray-actions-row">
        {controls}
        {status.stale && <span role="status">{runtimeLabel(status)}</span>}
      </div>
    );
  return (
    <section className="resource-controls" aria-label="Performance and AI resources">
      <div className="row" style={{ flexWrap: 'wrap', gap: 8 }}>
        <strong>AI resources</strong>
        <span className="badge">{runtimeLabel(status)}</span>
        {controls}
      </div>
      {status.stale && <small role="status">Showing the last known settings and readings.</small>}
      <div className="resource-metrics">
        <span>
          Server + chat <b>{size(status.ram_bytes)}</b>
        </span>
        <span>
          Chat RAM <b>{size(status.chat_bytes)}</b>
        </span>
        {status.available_bytes != null && (
          <span>
            Available RAM <b>{size(status.available_bytes)}</b>
          </span>
        )}
        {status.gpu_bytes != null && (
          <span>
            GPU 0 in use <b>{size(status.gpu_bytes)}</b>
          </span>
        )}
        {status.gpu_free != null && (
          <span>
            GPU 0 available <b>{size(status.gpu_free)}</b>
          </span>
        )}
        {status.analysis_sessions != null && (
          <span>
            Analysis sessions <b>{status.analysis_sessions}</b>
          </span>
        )}
        {!!status.last_reply_ms && (
          <span>
            Last response <b>{(status.last_reply_ms / 1000).toFixed(1)} s</b>
          </span>
        )}
      </div>
      {variant === 'settings' && (
        <>
          <small>
            Chat RAM is included in the server total. The desktop window uses additional memory.
          </small>
          <ActivityDetails status={status} />
        </>
      )}
      {status.automatic && (
        <small>
          Gaming was activated automatically.{' '}
          {p.auto_resume
            ? 'AI resumes after about 15 seconds outside a game.'
            : 'Choose a mode to resume AI.'}
        </small>
      )}
      {status.recommended && (
        <small>
          Suggested for current memory · {askAiLabel(status.recommended)}
          {status.gpu_free == null ? ' (RAM estimate)' : ' (RAM and GPU 0 estimate)'}
        </small>
      )}
      {status.model && (
        <small>
          {status.model} · {status.busy ? 'Active' : `idle ${status.idle_secs}s`}
          {status.context
            ? ` · ${status.context.toLocaleString()} tokens · ${status.visual ? 'image and text' : 'text only'}`
            : ''}
          {status.direct_load && ' · direct loading'}
          {status.buffered_load && ' · buffered loading'}
        </small>
      )}
      {status.memory_limited && !status.pressure && !gaming && (
        <div className="stack" style={{ gap: 6 }}>
          <small>
            Balanced will use Basic to keep memory available. A smaller model uses less RAM.
            Reducing GPU layers can make replies slower.
          </small>
          {variant === 'settings' && lighter}
        </div>
      )}
      {status.pressure && (
        <small>Background analysis is paused until memory recovers. Ask AI uses Basic.</small>
      )}
      {status.paused && <small>Photo analysis is paused in Settings.</small>}
      {status.throttle && <small>System load limit · {status.throttle.replaceAll('_', ' ')}</small>}
      {variant === 'settings' && (
        <>
          <EngineDetails />
          <HealthDetails paused={gaming || !!status.pressure || !!status.paused} />
          <div className="resource-modes">
            {(['gaming', 'balanced', 'maximum'] as const).map((mode) => (
              <button
                className="button"
                type="button"
                key={mode}
                disabled={busy || (status.busy && mode !== 'gaming')}
                aria-pressed={mode === status.mode}
                onClick={() => preset(mode)}
              >
                {mode[0].toUpperCase() + mode.slice(1)}
              </button>
            ))}
          </div>
          <p className="view-subtitle">
            {gaming
              ? 'Chat uses Basic. Semantic inference, photo analysis and automatic merging are suspended. Browsing and metadata search stay available.'
              : p.mode === 'balanced'
                ? 'Simple filters work without starting the chat model. Balanced limits chat threads and pauses background analysis during chat or low memory.'
                : 'Allows background analysis under memory pressure. Chat still loads on demand.'}
          </p>
          <div className="resource-fields">
            {(
              [
                [
                  'chat_idle_secs',
                  'Release idle chat',
                  [
                    [0, 'After each reply'],
                    [30, '30 seconds'],
                    [60, '1 minute'],
                    [300, '5 minutes'],
                    [900, '15 minutes'],
                  ],
                ],
                [
                  'cpu_threads',
                  'Chat CPU threads',
                  [1, 2, 4, 6, 8, 12, 16, 24, 32].map((n) => [n, String(n)]),
                ],
                [
                  'gpu_layers',
                  'Chat GPU layers',
                  [
                    [0, 'CPU only'],
                    [4, '4'],
                    [8, '8'],
                    [12, '12'],
                    [16, '16'],
                    [24, '24'],
                    [32, '32'],
                    [99, 'All available'],
                  ],
                ],
                [
                  'context',
                  'Text context',
                  [4096, 8192, 16384, 32768].map((n) => [n, `${n} tokens`]),
                ],
                [
                  'ram_reserve_mib',
                  'Keep RAM available',
                  [
                    [0, 'Automatic'],
                    ...[1, 2, 3, 4, 6, 8, 12, 16, 24, 32, 48, 64].map((n) => [
                      n * 1024,
                      `${n} GiB`,
                    ]),
                  ],
                ],
                [
                  'vram_reserve_mib',
                  'Keep GPU memory available',
                  [
                    [0, 'Automatic'],
                    [512, '512 MiB'],
                    ...[1, 2, 3, 4, 6, 8, 12, 16, 24, 32].map((n) => [n * 1024, `${n} GiB`]),
                  ],
                ],
                [
                  'min_appearances',
                  'Sightings to create a person',
                  [2, 3, 4, 5, 6, 8, 10, 15, 20].map((n) => [n, String(n)]),
                ],
              ] as [keyof ResourcePolicy, string, [number, string][]][]
            ).map(([key, label, options]) => (
              <label key={key}>
                {label}
                <select
                  className="text-input"
                  disabled={
                    busy || (status.busy && ['cpu_threads', 'gpu_layers', 'context'].includes(key))
                  }
                  value={Number(p[key] ?? 0)}
                  onChange={(e) => void action({ [key]: Number(e.target.value) })}
                >
                  {options.map(([n, t]) => (
                    <option key={n} value={n}>
                      {t}
                    </option>
                  ))}
                </select>
              </label>
            ))}
            <label>
              Face matching
              <select
                className="text-input"
                value={p.sensitivity ?? 'conservative'}
                disabled={busy}
                onChange={(e) =>
                  void action({
                    sensitivity: e.currentTarget.value as ResourcePolicy['sensitivity'],
                  })
                }
              >
                <option value="conservative">Conservative</option>
                <option value="balanced">Balanced</option>
                <option value="aggressive">Aggressive</option>
              </select>
            </label>
          </div>
          <small>
            Balanced reserves leave room for other apps. Automatic keeps 10% of RAM (1–4 GiB) and
            512 MiB of GPU memory free.
          </small>
          {status.auto_supported && (
            <div className="stack" style={{ gap: 4 }}>
              <label>
                <input
                  type="checkbox"
                  checked={!!p.prefer_direct_load}
                  disabled={busy || status.busy}
                  onChange={(e) => void action({ prefer_direct_load: e.currentTarget.checked })}
                />{' '}
                Reduce chat RAM with direct loading
              </label>
              <small>
                Balanced can load large models directly with 8 or more GPU layers, or use buffered
                reads for Smarter on CPU. Both need extra Windows commit space. If space is tight,
                the model uses standard loading.
                {status.commit_free != null && ` Available to commit · ${size(status.commit_free)}`}
              </small>
            </div>
          )}
          {status.auto_supported && (
            <GameSettings
              key={(p.game_apps ?? []).join(',')}
              policy={p}
              busy={busy}
              save={action}
            />
          )}
          <small>
            Conservative needs stronger evidence for each match. Aggressive can reduce duplicate
            profiles, with more risk of grouping different people. Existing groups stay unchanged
            until reviewed.
          </small>
          <label>
            <input
              type="checkbox"
              disabled={busy}
              checked={p.auto_merge}
              onChange={(e) => void action({ auto_merge: e.target.checked })}
            />{' '}
            Automatically merge high-confidence people
          </label>
          <label>
            <input
              type="checkbox"
              disabled={busy}
              checked={p.release_on_hide}
              onChange={(e) => void action({ release_on_hide: e.target.checked })}
            />{' '}
            Release idle models on desktop hide and shorten the chat timeout when leaving Ask AI
          </label>
          <small>
            These settings apply to everyone on this server. Gaming and Unload stop active chat.
            Finish or stop a reply before changing chat hardware settings. A visual double-check
            needs at least 16,384 tokens.
          </small>
        </>
      )}
    </section>
  );
}
export function ResourcePanel({ variant }: { variant?: 'tray' | 'status' }) {
  const status = useRuntime(false, variant !== 'tray');
  return <ResourceControls variant={variant} status={status} />;
}

function EngineDetails() {
  const [counts, setCounts] = useState<EngineProgress>();
  const [loading, setLoading] = useState(false);
  const [failed, setFailed] = useState(false);
  const refresh = async () => {
    setFailed(false);
    setLoading(true);
    try {
      setCounts(await getEngineProgress());
    } catch {
      setFailed(true);
    } finally {
      setLoading(false);
    }
  };
  return (
    <details
      onToggle={(event) => {
        if (event.currentTarget.open && !loading) void refresh();
      }}
    >
      <summary>Photo analysis progress</summary>
      {counts && (
        <>
          {(
            [
              ['Image search', counts.vision, counts.vision_errors],
              ['Faces', counts.faces, counts.face_errors],
              ['Text in photos', counts.ocr, counts.ocr_errors],
            ] as const
          ).map(([label, done, errors]) => (
            <div key={label} className="engine-progress">
              <span>{label}</span>
              <progress value={done} max={counts.total || 1} aria-label={label} />
              <span>
                {done.toLocaleString()} / {counts.total.toLocaleString()}
                {errors > 0 ? ` · ${errors} failed` : ''}
              </span>
            </div>
          ))}
          <small>
            Online library · {counts.retrying} waiting to retry · {counts.pending_vectors} vector
            writes pending. Older photos with no detected faces or text are counted after their next
            scan.
          </small>
        </>
      )}
      {failed && <p role="alert">Unable to read progress.</p>}
      <button className="button" type="button" disabled={loading} onClick={() => void refresh()}>
        {loading ? 'Counting…' : 'Refresh counts'}
      </button>
    </details>
  );
}

function GameSettings({
  policy,
  busy,
  save,
}: {
  policy: ResourcePolicy;
  busy: boolean;
  save: (p: Partial<ResourcePolicy>) => Promise<void>;
}) {
  const [text, setText] = useState((policy.game_apps ?? []).join(', '));
  const names = [
    ...new Set(
      text
        .split(/[,\n]/)
        .map((s) => s.trim())
        .filter(Boolean),
    ),
  ];
  const invalid = names.length > 32 || names.some((n) => n.length > 140 || /[\\/:]/.test(n));
  return (
    <div className="game-settings">
      <label>
        <input
          type="checkbox"
          checked={!!policy.auto_gaming}
          disabled={busy}
          onChange={(e) => void save({ auto_gaming: e.currentTarget.checked })}
        />{' '}
        Switch to Gaming automatically on Windows
      </label>
      {policy.auto_gaming && (
        <>
          <small>
            Checks for full-screen Direct3D games or a foreground app listed below. Entering Gaming
            stops active AI work for everyone on this server.
          </small>
          <label>
            Additional app names
            <input
              className="text-input"
              value={text}
              disabled={busy}
              placeholder="game.exe, simulator.exe"
              onChange={(e) => setText(e.currentTarget.value)}
            />
          </label>
          {invalid && <small role="alert">Use up to 32 executable names without file paths.</small>}
          <button
            disabled={busy || invalid || names.join(',') === (policy.game_apps ?? []).join(',')}
            type="button"
            className="button"
            onClick={() => void save({ game_apps: names })}
          >
            Save app list
          </button>
          <label>
            <input
              type="checkbox"
              checked={policy.auto_resume ?? true}
              disabled={busy}
              onChange={(e) => void save({ auto_resume: e.currentTarget.checked })}
            />{' '}
            Resume the previous mode when the game leaves the foreground
          </label>
        </>
      )}
    </div>
  );
}

function ActivityDetails({ status: s }: { status: RuntimeStatus }) {
  if (!s.activity) return null;
  const duration = (ms: number) => (ms < 1000 ? `${ms} ms` : `${(ms / 1000).toFixed(1)} s`);
  const pct = (value?: number) => (value == null ? '—' : `${value.toFixed(1)}%`);
  return (
    <details>
      <summary>Performance details</summary>
      <div className="resource-metrics">
        <span>
          System CPU <b>{pct(s.system_cpu_percent)}</b>
        </span>
        <span>
          Server + chat CPU <b>{pct(s.cpu_percent)}</b>
        </span>
        <span>
          Chat CPU <b>{pct(s.chat_cpu_percent)}</b>
        </span>
      </div>
      <div className="activity-table">
        <table>
          <thead>
            <tr>
              <th>Task</th>
              <th>Active</th>
              <th>Completed</th>
              <th>Last</th>
              <th>Average</th>
            </tr>
          </thead>
          <tbody>
            {(
              [
                ['recognition', 'Faces'],
                ['text', 'Text recognition'],
                ['thumbs', 'Thumbnails'],
                ['indexing', 'Indexing'],
                ['search', 'Search'],
              ] as const
            ).map(([key, title]) => {
              const sample = s.activity?.[key];
              if (!sample) return null;
              return (
                <tr key={key}>
                  <th scope="row">{title}</th>
                  <td>{sample.active}</td>
                  <td>{sample.completed.toLocaleString()}</td>
                  <td>{sample.completed ? duration(sample.last_ms) : '—'}</td>
                  <td>
                    {sample.completed
                      ? duration(Math.round(sample.total_ms / sample.completed))
                      : '—'}
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
      <small>
        Wall time since the server started. Tasks may overlap. GPU memory covers all apps on GPU 0.
      </small>
    </details>
  );
}

function HealthDetails({ paused }: { paused: boolean }) {
  const [report, setReport] = useState<LibraryHealth>();
  const [running, setRunning] = useState(false);
  const [repaired, setRepaired] = useState(false);
  const [error, setError] = useState('');
  const run = async (repair: boolean) => {
    setRunning(true);
    setError('');
    try {
      setReport(await checkLibraryHealth(repair));
      setRepaired(repair);
      if (repair) window.dispatchEvent(new Event(eventName));
    } catch (e) {
      setError(e instanceof Error ? e.message : 'Could not check the library.');
    } finally {
      setRunning(false);
    }
  };
  return (
    <details>
      <summary>Library health</summary>
      <small>
        Checks online photos, the active image index, faces and thumbnails. Large libraries may take
        a while. The check does not run models.
      </small>
      {report && !repaired && (
        <>
          <div className="resource-metrics">
            {(
              [
                ['Online items', report.assets],
                ['Incomplete analysis', report.incomplete],
                ['Failed analysis', report.failed],
                ['Missing image vectors', report.missing_vision_vectors],
                ['Missing face vectors', report.missing_face_vectors],
                ['Missing thumbnails', report.missing_thumbnails],
                ['Pending thumbnails', report.pending_thumbnails],
                ['Empty people', report.empty_people],
                ['Pending vector writes', report.pending_writes],
              ] as const
            ).map(([label, n]) => (
              <span key={label}>
                {label}
                <b>{n.toLocaleString()}</b>
              </span>
            ))}
          </div>
          <small>
            Empty profiles and original photos are kept. Repairs retry failed analysis, rebuild
            missing vectors and reset missing thumbnails. A face must be detected again to restore
            its vector.
          </small>
          {!report.affected_assets && !report.unreadable_thumbnails && (
            <p role="status">No repairs needed for the checked items.</p>
          )}
        </>
      )}
      {report && repaired && (
        <p role="status">
          Queued {report.queued.toLocaleString()} items for analysis and reset{' '}
          {report.reset_thumbnails.toLocaleString()} thumbnails.{' '}
          {paused ? 'Analysis will wait until it resumes.' : 'Check again after indexing finishes.'}
        </p>
      )}
      {!!report?.unreadable_thumbnails && (
        <p role="status">
          Skipped {report.unreadable_thumbnails.toLocaleString()} unreadable thumbnails. Check the
          thumbnail drive and folder permissions, then run the check again.
        </p>
      )}
      {error && <p role="alert">{error}</p>}
      <div className="resource-modes">
        <button type="button" className="button" disabled={running} onClick={() => void run(false)}>
          {running ? 'Checking…' : report ? 'Check again' : 'Check library'}
        </button>
        {report && report.affected_assets > 0 && !repaired && (
          <button
            type="button"
            className="button"
            disabled={running}
            onClick={() => void run(true)}
          >
            Queue repairs for {report.affected_assets.toLocaleString()}{' '}
            {report.affected_assets === 1 ? 'item' : 'items'}
          </button>
        )}
      </div>
    </details>
  );
}
