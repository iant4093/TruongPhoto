import React from 'react';
import { CalendarHeart, Copy, FolderHeart, Images, MapPin, Sparkles, Users } from 'lucide-react';
import { useAppStore } from '../store/useAppStore';
import type { NavTab, ThrottleStatus } from '../types/api';
import { Sidebar, type SidebarPage } from './Sidebar';

export const PRIMARY_NAV_ITEMS: ReadonlyArray<SidebarPage<NavTab>> = [
  { key: 'timeline', label: 'Timeline', icon: Images },
  { key: 'chat', label: 'Ask AI', icon: Sparkles },
  { key: 'people', label: 'People', icon: Users },
  { key: 'albums', label: 'Albums', icon: FolderHeart },
  { key: 'memories', label: 'Memories', icon: CalendarHeart },
  { key: 'map', label: 'Map', icon: MapPin },
  { key: 'duplicates', label: 'Clean up', icon: Copy },
];

export function formatThrottlePillLabel(throttle: ThrottleStatus): string {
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

/** The shared sidebar with TruongPhoto's pages and its Photos / Server card. */
export const PhotoSidebar: React.FC<{ showStatusBanner?: boolean }> = ({
  showStatusBanner = true,
}) => {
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

  const serverState = !wsConnected
    ? navigator.onLine === false
      ? 'Offline'
      : 'Connecting…'
    : activeJobCount > 0
      ? 'Indexing…'
      : aiBusy
        ? 'Analyzing…'
        : 'Ready';

  return (
    <Sidebar<NavTab>
      appName="TruongPhoto"
      pages={PRIMARY_NAV_ITEMS.filter((p) => p.key !== 'map' || hasLocations)}
      active={activeNav}
      onSelect={setActiveNav}
      showStatusBanner={showStatusBanner}
      status={{
        page: activeNav,
        isActive: inspectorOpen,
        title: 'Open Server Status & Activity',
        onOpen: () => {
          selectAsset(null);
          toggleInspector();
        },
        rows: [
          { label: 'Photos', value: assetCount.toLocaleString() },
          { label: 'Server', value: serverState, dot: wsConnected ? 'ok' : 'off' },
        ],
        footer: throttleStatus?.active ? (
          <div className="throttle-pill" role="status">
            {formatThrottlePillLabel(throttleStatus)}
          </div>
        ) : null,
      }}
    />
  );
};
