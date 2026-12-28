import {
  useCallback,
  useId,
  useLayoutEffect,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyEvent,
} from 'react';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../lib/escapeStack';
import { cycleDialogTab } from '../lib/dialogFocus';

/** A button with a short action menu. Place its menu items outside the Tab order. */
export function useActionMenu() {
  const [open, setOpen] = useState(false);
  const trigger = useRef<HTMLButtonElement>(null);
  const lastFirst = useRef(false);
  const menuId = useId();
  const dismiss = useCallback(() => setOpen(false), []);
  const close = useCallback(() => {
    trigger.current?.focus({ preventScroll: true });
    setOpen(false);
  }, []);
  useLayoutEffect(() => {
    if (!open) return;
    const menu = document.getElementById(menuId);
    if (!menu) return;
    const items = () =>
      Array.from(menu.querySelectorAll<HTMLButtonElement>('button[role^=menuitem]:enabled'));
    const layer = pushEscapeLayer();
    const options = items();
    options[lastFirst.current ? options.length - 1 : 0]?.focus({ preventScroll: true });
    const onOutside = (event: Event) => {
      if (
        event.target instanceof Node &&
        !menu.contains(event.target) &&
        !trigger.current?.contains(event.target)
      )
        dismiss();
    };
    const onKey = (event: KeyboardEvent) => {
      if (
        !isTopEscapeLayer(layer) ||
        event.defaultPrevented ||
        event.metaKey ||
        event.ctrlKey ||
        event.altKey
      )
        return;
      if (event.key === 'Tab') {
        // Continue from the trigger, respecting a surrounding dialog.
        close();
        cycleDialogTab(event, trigger.current?.closest('[role="dialog"]') ?? null);
        return;
      }
      if (event.key === 'Escape') {
        event.preventDefault();
        event.stopPropagation();
        close();
        return;
      }
      if (!['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(event.key)) return;
      event.preventDefault();
      event.stopPropagation();
      const enabled = items();
      if (!enabled.length) return;
      const current = enabled.findIndex((el) => el === document.activeElement);
      const next =
        event.key === 'Home'
          ? 0
          : event.key === 'End'
            ? enabled.length - 1
            : (current + (event.key === 'ArrowUp' ? -1 : 1) + enabled.length) % enabled.length;
      enabled[next]?.focus();
    };
    document.addEventListener('keydown', onKey, true);
    document.addEventListener('pointerdown', onOutside);
    document.addEventListener('focusin', onOutside);
    return () => {
      document.removeEventListener('keydown', onKey, true);
      document.removeEventListener('pointerdown', onOutside);
      document.removeEventListener('focusin', onOutside);
      popEscapeLayer(layer);
    };
  }, [open, menuId, dismiss, close]);
  return {
    open,
    menuId,
    close,
    dismiss,
    triggerProps: {
      ref: trigger,
      'aria-expanded': open,
      'aria-controls': open ? menuId : undefined,
      'aria-haspopup': 'menu' as const,
      onClick: () => {
        lastFirst.current = false;
        setOpen((previous) => !previous);
      },
      onKeyDown: (event: ReactKeyEvent<HTMLButtonElement>) => {
        if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
          event.preventDefault();
          lastFirst.current = event.key === 'ArrowUp';
          setOpen(true);
        }
      },
    },
  };
}
