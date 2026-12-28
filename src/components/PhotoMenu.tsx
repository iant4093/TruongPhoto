// TruongPhoto's own right-click menus (photos, albums, people, the viewer): `openContextMenu`
// from a row's handler. In the desktop app, clicks nothing handled go to the shared
// ContextMenu.tsx (editing items plus `photoAppItems`); in a browser, this host shows them.
import React, { useEffect, useRef } from 'react';
import { createPortal } from 'react-dom';
import { create } from 'zustand';
import { RefreshCw, Settings, Sparkles, Upload } from 'lucide-react';
import type { ContextMenuItem } from './ContextMenu';
import { useContextActions } from './useContextActions';
import { isTauri } from '../lib/tauri';
import { useAppStore } from '../store/useAppStore';

export type ContextMenuEntry =
  | {
      type?: 'item';
      id: string;
      label: string;
      icon?: React.ReactNode;
      shortcut?: string;
      danger?: boolean;
      disabled?: boolean;
      onSelect: () => void | Promise<void>;
    }
  | {
      type: 'separator';
      id: string;
    };

interface ContextMenuState {
  open: boolean;
  x: number;
  y: number;
  items: ContextMenuEntry[];
  target: EventTarget | null;
  openAt: (x: number, y: number, items: ContextMenuEntry[], target: EventTarget | null) => void;
  close: () => void;
}

export const useContextMenuStore = create<ContextMenuState>((set) => ({
  open: false,
  x: 0,
  y: 0,
  items: [],
  target: null,
  openAt: (x, y, items, target) => set({ open: true, x, y, items, target }),
  close: () => set({ open: false, items: [], target: null }),
}));

export function openContextMenu(event: React.MouseEvent, items: ContextMenuEntry[]): void {
  event.preventDefault();
  event.stopPropagation();
  if (items.length === 0) return;
  useContextMenuStore.getState().openAt(event.clientX, event.clientY, items, event.target);
}

function isEditableTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  if (target.isContentEditable) return true;
  const tag = target.tagName;
  if (tag === 'TEXTAREA') return true;
  if (tag === 'INPUT') {
    const input = target as HTMLInputElement;
    const type = (input.type || 'text').toLowerCase();
    return ['text', 'search', 'password', 'email', 'url', 'tel', 'number'].includes(type);
  }
  return false;
}

/** The app's own items for a right-click on nothing in particular (empty when signed out). */
function photoDefaultEntries(): ContextMenuEntry[] {
  const store = useAppStore.getState();
  if (!store.authenticated) return [];

  // Same rule as the header's Upload button: contributors need the uploads folder.
  const canUpload =
    store.user?.role === 'admin' ||
    (store.user?.role === 'contributor' && store.folders.some((f) => f.is_managed_uploads));
  const defaultItems: ContextMenuEntry[] = [
    {
      id: 'ctx-ask-ai',
      label: 'Ask AI Assistant',
      icon: <Sparkles size={14} />,
      shortcut:
        typeof navigator !== 'undefined' && /Mac/.test(navigator.platform) ? '⌘K' : 'Ctrl+K',
      onSelect: () => store.setActiveNav('chat'),
    },
    {
      id: 'ctx-refresh',
      label: 'Refresh Library',
      icon: <RefreshCw size={14} />,
      onSelect: () => {
        store.bumpLibraryRevision();
        void store.refreshSystemInfo().catch(() => {});
      },
    },
  ];

  if (canUpload) {
    defaultItems.push({
      id: 'ctx-upload',
      label: 'Upload Photos & Videos…',
      icon: <Upload size={14} />,
      onSelect: () => store.setUploadModalOpen(true),
    });
  }

  defaultItems.push(
    { type: 'separator', id: 'ctx-sep-nav' },
    {
      id: 'ctx-settings',
      label: 'Open Settings',
      icon: <Settings size={14} />,
      onSelect: () => store.setActiveNav('settings'),
    },
  );
  return defaultItems;
}

/** The same items for the shared desktop menu (ContextMenu.tsx). */
export function photoAppItems(): ContextMenuItem[] {
  return photoDefaultEntries().flatMap((entry) =>
    entry.type === 'separator'
      ? []
      : [{ label: entry.label, icon: entry.icon, disabled: entry.disabled, run: entry.onSelect }],
  );
}

export const PhotoMenuHost: React.FC = () => {
  const open = useContextMenuStore((s) => s.open);
  const x = useContextMenuStore((s) => s.x);
  const y = useContextMenuStore((s) => s.y);
  const items = useContextMenuStore((s) => s.items);
  const target = useContextMenuStore((s) => s.target);
  const dismiss = useContextMenuStore((s) => s.close);
  const menuRef = useRef<HTMLDivElement | null>(null);
  const close = useContextActions(menuRef, open ? items : null, x, y, dismiss, target);

  // Global right-click interceptor: replace raw browser context menu on desktop surfaces
  // while preserving native copy/image menus on touch devices and when text is selected.
  useEffect(() => {
    // The desktop app uses the shared menu (ContextMenu.tsx) for these clicks.
    if (isTauri()) return;
    const onGlobalContextMenu = (event: MouseEvent) => {
      if (event.defaultPrevented) return;
      if (isEditableTarget(event.target)) return;
      if (
        !isTauri() &&
        typeof window !== 'undefined' &&
        typeof window.matchMedia === 'function' &&
        window.matchMedia('(pointer: coarse)').matches
      ) {
        return;
      }
      if (
        typeof window !== 'undefined' &&
        (window.getSelection?.()?.toString().trim().length ?? 0) > 0
      ) {
        return;
      }

      event.preventDefault();
      const defaultItems = photoDefaultEntries();
      if (defaultItems.length === 0) return;
      useContextMenuStore
        .getState()
        .openAt(event.clientX, event.clientY, defaultItems, event.target);
    };

    document.addEventListener('contextmenu', onGlobalContextMenu);
    return () => document.removeEventListener('contextmenu', onGlobalContextMenu);
  }, []);

  if (!open || items.length === 0) return null;

  return createPortal(
    <div
      ref={menuRef}
      role="menu"
      aria-label="Context actions"
      className="context-menu"
      tabIndex={-1}
      onContextMenu={(e) => e.preventDefault()}
    >
      {items.map((entry) => {
        if (entry.type === 'separator') {
          return <div key={entry.id} role="separator" className="context-menu-separator" />;
        }
        return (
          <button
            key={entry.id}
            type="button"
            role="menuitem"
            disabled={entry.disabled}
            className={`context-menu-item${entry.danger ? ' is-danger' : ''}`}
            tabIndex={-1}
            onMouseMove={(e) => e.currentTarget.focus({ preventScroll: true })}
            onClick={() => {
              if (entry.disabled) return;
              close();
              void entry.onSelect();
            }}
          >
            <span className="context-menu-item-main">
              {entry.icon && <span className="context-menu-icon">{entry.icon}</span>}
              <span>{entry.label}</span>
            </span>
            {entry.shortcut && <span className="context-menu-shortcut">{entry.shortcut}</span>}
          </button>
        );
      })}
    </div>,
    document.body,
  );
};
