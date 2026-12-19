// TruongPhoto's own right-click menus (photos, albums, people, the viewer): `openContextMenu`
// from a row's handler. In the desktop app, clicks nothing handled go to the shared
// ContextMenu.tsx (editing items plus `photoAppItems`); in a browser, this host shows them.
import React, { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { create } from 'zustand';
import { RefreshCw, Settings, Sparkles, Upload } from 'lucide-react';
import type { ContextMenuItem } from './ContextMenu';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../lib/escapeStack';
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
  openAt: (x: number, y: number, items: ContextMenuEntry[]) => void;
  close: () => void;
}

export const useContextMenuStore = create<ContextMenuState>((set) => ({
  open: false,
  x: 0,
  y: 0,
  items: [],
  openAt: (x, y, items) => set({ open: true, x, y, items }),
  close: () => set({ open: false, items: [] }),
}));

export function openContextMenu(event: React.MouseEvent, items: ContextMenuEntry[]): void {
  event.preventDefault();
  event.stopPropagation();
  if (items.length === 0) return;
  useContextMenuStore.getState().openAt(event.clientX, event.clientY, items);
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
  const close = useContextMenuStore((s) => s.close);

  const menuRef = useRef<HTMLDivElement | null>(null);
  const [measuredCoords, setMeasuredCoords] = useState<{
    key: string;
    left: number;
    top: number;
  } | null>(null);
  const [activeIdx, setActiveIdx] = useState<number>(-1);
  const openKey = `${x}:${y}:${items.length}`;

  const clampEstimate = () => {
    const vw = typeof window !== 'undefined' ? window.innerWidth : 1280;
    const vh = typeof window !== 'undefined' ? window.innerHeight : 800;
    const pad = 8;
    const estW = 216;
    const estH = Math.min(340, items.length * 34 + 12);
    return {
      left: Math.max(pad, Math.min(x, vw - estW - pad)),
      top: Math.max(pad, Math.min(y, vh - estH - pad)),
    };
  };
  const coords =
    measuredCoords && measuredCoords.key === openKey ? measuredCoords : clampEstimate();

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
      useContextMenuStore.getState().openAt(event.clientX, event.clientY, defaultItems);
    };

    document.addEventListener('contextmenu', onGlobalContextMenu);
    return () => document.removeEventListener('contextmenu', onGlobalContextMenu);
  }, []);

  useLayoutEffect(() => {
    if (!open) return;
    setActiveIdx(-1);
    const el = menuRef.current;
    const width = el?.offsetWidth ?? 216;
    const height = el?.offsetHeight ?? Math.min(340, items.length * 34 + 12);
    const pad = 8;
    const left = Math.max(pad, Math.min(x, window.innerWidth - width - pad));
    const top = Math.max(pad, Math.min(y, window.innerHeight - height - pad));
    setMeasuredCoords({ key: openKey, left, top });
  }, [open, openKey, x, y, items.length]);

  const activeIdxRef = useRef(activeIdx);
  activeIdxRef.current = activeIdx;

  useEffect(() => {
    if (!open) return;
    const layer = pushEscapeLayer();

    const onPointerDown = (event: PointerEvent) => {
      if (event.target instanceof Node && menuRef.current?.contains(event.target)) {
        return;
      }
      close();
    };

    const onScrollOrResize = () => close();

    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape' && isTopEscapeLayer(layer)) {
        event.preventDefault();
        event.stopPropagation();
        close();
        return;
      }
      const actionIndices = items
        .map((it, idx) => (it.type !== 'separator' && !it.disabled ? idx : -1))
        .filter((idx) => idx >= 0);
      if (actionIndices.length === 0) return;

      if (event.key === 'ArrowDown') {
        event.preventDefault();
        const curPos = actionIndices.indexOf(activeIdxRef.current);
        const nextPos = curPos < 0 ? 0 : (curPos + 1) % actionIndices.length;
        setActiveIdx(actionIndices[nextPos]);
      } else if (event.key === 'ArrowUp') {
        event.preventDefault();
        const curPos = actionIndices.indexOf(activeIdxRef.current);
        const nextPos =
          curPos < 0
            ? actionIndices.length - 1
            : (curPos - 1 + actionIndices.length) % actionIndices.length;
        setActiveIdx(actionIndices[nextPos]);
      } else if (event.key === 'Enter' && activeIdxRef.current >= 0) {
        const entry = items[activeIdxRef.current];
        if (entry && entry.type !== 'separator' && !entry.disabled) {
          event.preventDefault();
          close();
          void entry.onSelect();
        }
      }
    };

    document.addEventListener('pointerdown', onPointerDown, true);
    document.addEventListener('keydown', onKeyDown);
    window.addEventListener('scroll', onScrollOrResize, true);
    window.addEventListener('resize', onScrollOrResize);
    return () => {
      document.removeEventListener('pointerdown', onPointerDown, true);
      document.removeEventListener('keydown', onKeyDown);
      window.removeEventListener('scroll', onScrollOrResize, true);
      window.removeEventListener('resize', onScrollOrResize);
      popEscapeLayer(layer);
    };
  }, [close, items, open]);

  if (!open || items.length === 0) return null;

  return createPortal(
    <div
      ref={menuRef}
      role="menu"
      aria-label="Context actions"
      className="context-menu"
      style={{ left: coords.left, top: coords.top }}
      onContextMenu={(e) => e.preventDefault()}
    >
      {items.map((entry, idx) => {
        if (entry.type === 'separator') {
          return <div key={entry.id} role="separator" className="context-menu-separator" />;
        }
        return (
          <button
            key={entry.id}
            type="button"
            role="menuitem"
            disabled={entry.disabled}
            className={`context-menu-item${entry.danger ? ' is-danger' : ''}${idx === activeIdx ? ' is-highlighted' : ''}`}
            onMouseEnter={() => setActiveIdx(idx)}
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
