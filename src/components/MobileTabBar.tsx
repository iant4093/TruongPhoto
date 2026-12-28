import React from 'react';
import {
  CalendarHeart,
  Copy,
  FolderHeart,
  Images,
  LogOut,
  MapPin,
  MoreHorizontal,
  Settings as SettingsIcon,
  Sparkles,
  Users,
} from 'lucide-react';
import { useActionMenu } from './useActionMenu';
import { useAppStore } from '../store/useAppStore';
import type { NavTab } from '../types/api';

export const MOBILE_TABS: ReadonlyArray<
  readonly [NavTab, string, React.ComponentType<{ size?: number; strokeWidth?: number }>]
> = [
  ['timeline', 'Timeline', Images],
  ['chat', 'Ask AI', Sparkles],
  ['people', 'People', Users],
  ['albums', 'Albums', FolderHeart],
];

const MORE_TABS: ReadonlyArray<
  readonly [NavTab, string, React.ComponentType<{ size?: number; strokeWidth?: number }>]
> = [
  ['memories', 'Memories', CalendarHeart],
  ['map', 'Map', MapPin],
  ['duplicates', 'Clean up', Copy],
  ['settings', 'Settings', SettingsIcon],
];

const MORE_TAB_KEYS = new Set<NavTab>([
  'favorites',
  'memories',
  'map',
  'duplicates',
  'trash',
  'settings',
]);

export const MobileTabBar: React.FC<{
  activeNav?: NavTab;
  onSelect?: (nav: NavTab) => void;
}> = ({ activeNav: activeNavProp, onSelect }) => {
  const storeActiveNav = useAppStore((s) => s.activeNav);
  const storeSetActiveNav = useAppStore((s) => s.setActiveNav);
  const logout = useAppStore((s) => s.logout);
  const user = useAppStore((s) => s.user);
  const more = useActionMenu();

  const hasLocations = useAppStore((s) => s.systemInfo?.stats.has_locations === true);
  const currentNav = activeNavProp ?? storeActiveNav;
  const selectNav = onSelect ?? storeSetActiveNav;
  const moreActive = MORE_TAB_KEYS.has(currentNav);

  return (
    <nav aria-label="Mobile navigation" className="mobile-tabbar">
      {more.open && (
        <div className="mobile-more-sheet" id={more.menuId} role="menu" aria-label="More views">
          {MORE_TABS.filter(([key]) => key !== 'map' || hasLocations).map(([key, label, Icon]) => {
            const active = currentNav === key;
            return (
              <button
                key={key}
                type="button"
                role="menuitem"
                tabIndex={-1}
                className={`mobile-more-item${active ? ' is-active' : ''}`}
                aria-current={active ? 'page' : undefined}
                onClick={() => {
                  selectNav(key);
                  more.close();
                }}
              >
                <Icon size={16} strokeWidth={1.6} />
                <span>{label}</span>
              </button>
            );
          })}
          {user && (
            <button
              type="button"
              role="menuitem"
              tabIndex={-1}
              className="mobile-more-item mobile-more-signout"
              onClick={() => {
                more.close();
                void logout();
              }}
            >
              <LogOut size={16} strokeWidth={1.6} />
              <span>Sign Out ({user.display_name})</span>
            </button>
          )}
        </div>
      )}

      {MOBILE_TABS.map(([key, label, Icon]) => {
        const active = currentNav === key;
        return (
          <button
            key={key}
            type="button"
            className={`mobile-tabbar-item ${active ? 'is-active' : ''}`}
            aria-current={active ? 'page' : undefined}
            onClick={() => {
              more.dismiss();
              selectNav(key);
            }}
          >
            <Icon size={18} strokeWidth={1.6} />
            <span>{label}</span>
          </button>
        );
      })}

      <button
        type="button"
        className={`mobile-tabbar-item ${moreActive || more.open ? 'is-active' : ''}`}
        {...more.triggerProps}
      >
        <MoreHorizontal size={18} strokeWidth={1.6} />
        <span>More</span>
      </button>
    </nav>
  );
};
