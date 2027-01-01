// The left sidebar every desktop app shares: the app's name and icon (a window drag area), its
// pages, the status banner, a small status card and Settings at the bottom. `appShell.ts` reads
// `.sidebar-nav .nav-item` for Ctrl/Cmd+1–9 and the window title, so keep those class names.
// Apps keep it at src/components/Sidebar.tsx and pass their pages and status rows:
//
//   <Sidebar appName="TruongSync" active={page} onSelect={setPage}
//     pages={[{ key: 'import', label: 'Import', icon: HardDriveDownload }]}
//     status={{ page: 'activity', rows: [{ label: 'Queue', value: 'Idle' }] }} />
import React from 'react';
import { Settings as SettingsIcon } from 'lucide-react';
import { StatusBanner } from './Feedback';
import { dialogTriggerProps } from '../lib/dialogFocus';

type Icon = React.ComponentType<{ size?: number; strokeWidth?: number }>;

export interface SidebarPage<K extends string> {
  key: K;
  label: string;
  icon: Icon;
  /** A small number beside the label (updates waiting); hidden at 0. */
  count?: number;
}

export interface StatusRow {
  label: string;
  value: React.ReactNode;
  /** Adds a dot before the value: green when fine, amber when it needs a look. */
  dot?: 'ok' | 'warn' | 'off';
}

const inTauri = () => typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;
const nativeMacTitlebar = typeof navigator !== 'undefined' && /Mac/.test(navigator.platform);

export function Sidebar<K extends string>({
  appName,
  pages,
  active,
  onSelect,
  status,
  settingsKey = 'settings' as K,
  showStatusBanner = true,
}: {
  appName: string;
  pages: ReadonlyArray<SidebarPage<K>>;
  active: K;
  onSelect: (page: K) => void;
  /**
   * The status card above Settings; a click opens `page`. TruongPhoto: `onOpen` replaces opening
   * a page (its card toggles the server panel), `isActive` marks it open, `footer` goes under
   * the rows.
   */
  status?: {
    page: K;
    rows: StatusRow[];
    onOpen?: () => void;
    isActive?: boolean;
    title?: string;
    footer?: React.ReactNode;
  };
  settingsKey?: K;
  /** TruongPhoto hides the banner while the photo viewer or the phone layout is up. */
  showStatusBanner?: boolean;
}) {
  const item = (key: K, label: string, Icon: Icon, count?: number) => (
    <button
      key={key}
      type="button"
      aria-current={active === key ? 'page' : undefined}
      className={`nav-item ${active === key ? 'is-active' : ''}`}
      onClick={() => onSelect(key)}
    >
      <Icon size={16} strokeWidth={1.6} />
      <span>{label}</span>
      {count ? <span className="nav-count">{count}</span> : null}
    </button>
  );

  return (
    <aside className="app-sidebar">
      {inTauri() && nativeMacTitlebar && (
        <div className="sidebar-titlebar" data-tauri-drag-region />
      )}
      <div className="app-brand" data-tauri-drag-region>
        <img src="/app-icon.png" width={23} height={23} alt="" />
        <span>{appName}</span>
      </div>
      <nav aria-label="Primary navigation" className="sidebar-nav">
        {pages.map((p) => item(p.key, p.label, p.icon, p.count))}

        <div className="sidebar-spacer" />
        {showStatusBanner && <StatusBanner />}

        {status && (
          <button
            type="button"
            className={`sidebar-resources sidebar-status-trigger ${(status.isActive ?? active === status.page) ? 'is-active' : ''}`}
            aria-pressed={status.onOpen ? !!status.isActive : undefined}
            title={status.title}
            {...(status.onOpen ? dialogTriggerProps : {})}
            onClick={() => (status.onOpen ? status.onOpen() : onSelect(status.page))}
          >
            {status.rows.map((row) => (
              <div key={row.label} className="resource-row">
                <span>{row.label}</span>
                {row.dot ? (
                  <span className="row" style={{ gap: 5 }}>
                    <span
                      className={`ws-dot ${row.dot === 'ok' ? 'is-connected' : row.dot === 'warn' ? 'is-warn' : ''}`}
                      aria-hidden="true"
                    />
                    <span>{row.value}</span>
                  </span>
                ) : (
                  <span>{row.value}</span>
                )}
              </div>
            ))}
            {status.footer}
          </button>
        )}

        {item(settingsKey, 'Settings', SettingsIcon)}
      </nav>
    </aside>
  );
}
