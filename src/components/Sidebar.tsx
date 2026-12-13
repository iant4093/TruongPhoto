import React from 'react';
import {
  CalendarHeart,
  Copy,
  FolderHeart,
  Images,
  MapPin,
  Settings as SettingsIcon,
  Sparkles,
  Users,
} from 'lucide-react';
import { isTauri } from '../lib/tauri';
import { useAppStore } from '../store/useAppStore';
import type { NavTab, ThrottleStatus } from '../types/api';
import { StatusBanner } from './Feedback';
import { WindowControls, isWindowsPlatform } from './WindowControls';

export const PRIMARY_NAV_ITEMS: ReadonlyArray<
  readonly [NavTab, string, React.ComponentType<{ size?: number; strokeWidth?: number }>]
> = [
  ['timeline', 'Timeline', Images],
  ['chat', 'Ask AI', Sparkles],
  ['people', 'People', Users],
  ['albums', 'Albums', FolderHeart],
  ['memories', 'Memories', CalendarHeart],
  ['map', 'Map', MapPin],
  ['duplicates', 'Clean up', Copy],
];

const SETTINGS_NAV_ITEM = [
  'settings',
  'Settings',
  SettingsIcon,
] as const;

const nativeMacTitlebar =
  typeof navigator !== 'undefined' && /Mac/.test(navigator.platform);
const windowsCaption = !nativeMacTitlebar && isWindowsPlatform();

function formatThrottlePillLabel(throttle: ThrottleStatus): string {
  switch (throttle.reason) {
    case 'battery':
      return 'Paused · Battery';
    case 'fullscreen':
      return 'Paused · Full screen';
    case 'high_cpu':
      return 'Throttled · CPU';
    case 'sleep':
      return 'Sleeping';
    default:
      return 'Throttled';
  }
}

export const Sidebar: React.FC<{ showStatusBanner?: boolean }> = ({ showStatusBanner = true }) => {
  const activeNav = useAppStore((s) => s.activeNav);
  const setActiveNav = useAppStore((s) => s.setActiveNav);
  const assetCount = useAppStore((s) => s.systemInfo?.stats.asset_count ?? 0);
  // The Map only appears once some photo has a location (many cameras record none).
  const hasLocations = useAppStore((s) => s.systemInfo?.stats.has_locations === true);
  const wsConnected = useAppStore((s) => s.wsConnected);
  const throttleStatus = useAppStore((s) => s.throttleStatus);
  const activeJobCount = useAppStore((s) => Object.keys(s.activeJobs).length);
  const aiBusy = useAppStore((s) => s.aiBusy);
  const inspectorOpen = useAppStore((s) => s.inspectorOpen);
  const toggleInspector = useAppStore((s) => s.toggleInspector);
  const selectAsset = useAppStore((s) => s.selectAsset);

  const renderNavButton = (
    [key, label, Icon]: readonly [
      NavTab,
      string,
      React.ComponentType<{ size?: number; strokeWidth?: number }>,
    ],
  ) => (
    <button
      key={key}
      type="button"
      aria-current={activeNav === key ? 'page' : undefined}
      title={label}
      className={`nav-item ${activeNav === key ? 'is-active' : ''}`}
      onClick={() => setActiveNav(key)}
    >
      <Icon size={16} strokeWidth={1.6} />
      <span>{label}</span>
    </button>
  );

  return (
    <aside className="app-sidebar">
      {isTauri() && !windowsCaption && (
        <div className="sidebar-titlebar" data-tauri-drag-region>
          {!nativeMacTitlebar && <WindowControls />}
        </div>
      )}
      <div className="app-brand" data-tauri-drag-region>
        <img src="/app-icon.png" width={23} height={23} alt="" />
        <span>TruongPhoto</span>
      </div>
      <nav aria-label="Library navigation" className="sidebar-nav">
        {PRIMARY_NAV_ITEMS.filter(([key]) => key !== 'map' || hasLocations).map(renderNavButton)}
        <div className="sidebar-spacer" />
        {showStatusBanner && <StatusBanner />}
        <button
          type="button"
          className={`sidebar-resources sidebar-status-trigger${inspectorOpen ? ' is-active' : ''}`}
          aria-pressed={inspectorOpen}
          title="Open Server Status & Activity"
          onClick={() => {
            selectAsset(null);
            toggleInspector();
          }}
        >
          <div className="resource-row">
            <span>Photos</span>
            <span>{assetCount.toLocaleString()}</span>
          </div>
          <div className="resource-row">
            <span>Server</span>
            <span className="row" style={{ gap: 5 }}>
              <span
                className={`ws-dot ${wsConnected ? 'is-connected' : ''}`}
                aria-hidden="true"
              />
              <span>
                {activeJobCount > 0
                  ? 'Indexing…'
                  : !wsConnected
                    ? 'Offline'
                    : aiBusy
                      ? 'Analyzing…'
                      : 'Ready'}
              </span>
            </span>
          </div>
          {throttleStatus?.active && (
            <div className="throttle-pill" role="status">
              {formatThrottlePillLabel(throttleStatus)}
            </div>
          )}
        </button>
        {renderNavButton(SETTINGS_NAV_ITEM)}
      </nav>
    </aside>
  );
};
