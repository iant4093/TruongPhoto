// One way to show sizes, lengths of time and dates in every app, so "1.2 GB", "3m 05s" and
// "2h ago" read the same everywhere. Apps keep it at src/lib/format.ts and add their own
// wording-specific helpers below the shared ones.

const UNITS = ['KB', 'MB', 'GB', 'TB'] as const;

/** 512 B · 4.2 KB · 36.8 MB · 1.24 GB · 2.10 TB. A missing size reads "—". */
export function formatBytes(bytes: number | null | undefined): string {
  if (bytes == null || !Number.isFinite(bytes) || bytes < 0) return '—';
  if (bytes < 1024) return `${Math.round(bytes)} B`;
  let value = bytes / 1024;
  let unit = 0;
  while (value >= 1024 && unit < UNITS.length - 1) {
    value /= 1024;
    unit += 1;
  }
  const digits = value >= 100 ? 0 : value >= 10 ? 1 : unit >= 2 ? 2 : 1;
  return `${value.toFixed(digits)} ${UNITS[unit]}`;
}

/** A length of time in words: 450 ms · 42s · 3m 05s · 1h 04m · 2d 3h. */
export function formatDuration(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(ms) || ms < 0) return '—';
  if (ms < 1000) return `${Math.round(ms)} ms`;
  const totalSec = Math.round(ms / 1000);
  if (totalSec < 60) return `${totalSec}s`;
  const mins = Math.floor(totalSec / 60);
  const secs = totalSec % 60;
  if (mins < 60) return `${mins}m ${String(secs).padStart(2, '0')}s`;
  const hours = Math.floor(mins / 60);
  if (hours < 48) return `${hours}h ${String(mins % 60).padStart(2, '0')}m`;
  return `${Math.floor(hours / 24)}d ${hours % 24}h`;
}

/** A clock for media: 0:42 · 3:05 · 1:04:09. */
export function formatClock(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(ms) || ms < 0) return '0:00';
  const totalSec = Math.floor(ms / 1000);
  const hours = Math.floor(totalSec / 3600);
  const mins = Math.floor((totalSec % 3600) / 60);
  const secs = String(totalSec % 60).padStart(2, '0');
  return hours > 0 ? `${hours}:${String(mins).padStart(2, '0')}:${secs}` : `${mins}:${secs}`;
}

/** How long ago (or how soon): Just now · 5m ago · 3h ago · 2d ago · in 10m. Over a week, the date. */
export function formatRelativeTime(
  timestampMs: number | null | undefined,
  nowMs = Date.now(),
): string {
  if (timestampMs == null || !Number.isFinite(timestampMs) || timestampMs <= 0) return 'Never';
  const diff = nowMs - timestampMs;
  const future = diff < 0;
  const secs = Math.floor(Math.abs(diff) / 1000);
  if (secs < 60) return 'Just now';
  const say = (n: number, unit: string) => (future ? `in ${n}${unit}` : `${n}${unit} ago`);
  const mins = Math.floor(secs / 60);
  if (mins < 60) return say(mins, 'm');
  const hours = Math.floor(mins / 60);
  if (hours < 24) return say(hours, 'h');
  const days = Math.floor(hours / 24);
  if (days < 7) return say(days, 'd');
  return formatDate(timestampMs);
}

/** Dec 19, 2026 (the reader's own language and calendar). */
export function formatDate(timestampMs: number | null | undefined): string {
  if (timestampMs == null || !Number.isFinite(timestampMs) || timestampMs <= 0) return '—';
  return new Date(timestampMs).toLocaleDateString(undefined, {
    year: 'numeric',
    month: 'short',
    day: 'numeric',
  });
}

/** Dec 19, 2026, 3:05 PM (12- or 24-hour as the computer is set). */
export function formatDateTime(timestampMs: number | null | undefined): string {
  if (timestampMs == null || !Number.isFinite(timestampMs) || timestampMs <= 0) return '—';
  return new Date(timestampMs).toLocaleString(undefined, {
    year: 'numeric',
    month: 'short',
    day: 'numeric',
    hour: 'numeric',
    minute: '2-digit',
  });
}

/** 1 photo · 3 photos. */
export function plural(count: number, one: string, many = `${one}s`): string {
  return `${count.toLocaleString()} ${count === 1 ? one : many}`;
}

// ---- TruongPhoto ----

export const KB = 1024;
export const MB = 1024 * KB;
export const GB = 1024 * MB;
export const TB = 1024 * GB;

/** How long the server has been up, from seconds: 42s · 12m 5s · 3h 14m · 2d 4h. */
export function formatUptime(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds < 0) return '0s';
  const total = Math.floor(seconds);
  if (total < 60) return `${total}s`;
  const mins = Math.floor(total / 60);
  const secs = total % 60;
  if (mins < 60) return secs > 0 ? `${mins}m ${secs}s` : `${mins}m`;
  const hours = Math.floor(mins / 60);
  const remMins = mins % 60;
  if (hours < 24) return remMins > 0 ? `${hours}h ${remMins}m` : `${hours}h`;
  const days = Math.floor(hours / 24);
  const remHours = hours % 24;
  return remHours > 0 ? `${days}d ${remHours}h` : `${days}d`;
}

/** A date as YYYY-MM-DD in the local time zone (empty for an invalid time). */
export function formatLocalDate(ms: number): string {
  if (!Number.isFinite(ms)) return '';
  const d = new Date(ms);
  if (Number.isNaN(d.getTime())) return '';
  const month = String(d.getMonth() + 1).padStart(2, '0');
  const day = String(d.getDate()).padStart(2, '0');
  return `${d.getFullYear()}-${month}-${day}`;
}

/** Passes through standard URLs or resolves local paths safely in Tauri when available. */
export function toAssetUrl(pathOrUrl: string | null | undefined): string | null {
  if (!pathOrUrl) return null;
  if (/^(https?:|data:|blob:|asset:)/i.test(pathOrUrl) || pathOrUrl.startsWith('/')) {
    return pathOrUrl;
  }
  if (typeof window !== 'undefined') {
    const internals = (
      window as unknown as {
        __TAURI_INTERNALS__?: { convertFileSrc?: (path: string, protocol?: string) => string };
      }
    ).__TAURI_INTERNALS__;
    if (internals && typeof internals.convertFileSrc === 'function') {
      try {
        return internals.convertFileSrc(pathOrUrl);
      } catch {
        return pathOrUrl;
      }
    }
  }
  return pathOrUrl;
}

/** What the library computer's own trash is called (`platform` is the server's OS). */
export function systemTrashName(platform: string | null | undefined): string {
  if (platform === 'macos') return "the Mac's Trash";
  if (platform === 'windows') return 'the Recycle Bin';
  return "the computer's trash";
}
