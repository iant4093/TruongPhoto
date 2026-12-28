import { useCallback, useLayoutEffect, useRef, type RefObject } from 'react';
import { cycleDialogTab } from '../lib/dialogFocus';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../lib/escapeStack';

/** Both the desktop text menu and the photo menu can open over a viewer. */
export function useContextActions(
  root: RefObject<HTMLElement | null>,
  items: readonly unknown[] | null,
  x: number,
  y: number,
  dismiss: () => void,
  target: EventTarget | null,
) {
  const opener = useRef<HTMLElement | null>(null);
  const close = useCallback(() => {
    const previous = opener.current;
    if (previous?.isConnected && root.current?.contains(document.activeElement)) {
      previous.focus({ preventScroll: true });
    }
    dismiss();
  }, [dismiss, root]);
  useLayoutEffect(() => {
    const menu = root.current;
    if (!items?.length || !menu) {
      opener.current = null;
      return;
    }
    const layer = pushEscapeLayer();
    const active = document.activeElement;
    // WebKit can clear focus on a secondary click, even for a focused button.
    // Use the actual control (including a click on its thumbnail or icon).
    const trigger =
      target instanceof Element
        ? target.closest<HTMLElement>(
            'button:enabled, a[href], input:enabled, textarea:enabled, select:enabled, [contenteditable="true"], [tabindex="0"]',
          )
        : null;
    if (trigger && !menu.contains(trigger)) opener.current = trigger;
    else if (!menu.contains(active)) opener.current = active instanceof HTMLElement ? active : null;
    // offsetWidth/Height exclude the entry animation's scale.
    const pad = 8;
    menu.style.left = Math.max(pad, Math.min(x, window.innerWidth - menu.offsetWidth - pad)) + 'px';
    menu.style.top =
      Math.max(pad, Math.min(y, window.innerHeight - menu.offsetHeight - pad)) + 'px';
    menu.scrollTop = 0;
    menu.focus({ preventScroll: true });

    const outside = (event: Event) => {
      if (!(event.target instanceof Node && menu.contains(event.target))) dismiss();
    };
    const keydown = (event: KeyboardEvent) => {
      if (!isTopEscapeLayer(layer) || event.defaultPrevented || event.isComposing) return;
      const { key } = event;
      if (key === 'Tab') {
        close();
        cycleDialogTab(event, opener.current?.closest('[role="dialog"]') ?? null);
        return;
      }
      if (
        event.altKey ||
        event.ctrlKey ||
        event.metaKey ||
        !['Escape', 'Home', 'End', 'ArrowDown', 'ArrowUp', 'Enter', ' '].includes(key)
      )
        return;
      event.preventDefault();
      event.stopPropagation();
      if (key === 'Escape') {
        close();
        return;
      }
      const choices = Array.from(
        menu.querySelectorAll<HTMLElement>(
          '[role="menuitem"]:not(:disabled):not([aria-disabled="true"])',
        ),
      );
      if (!choices.length) return;
      const at = choices.findIndex((item) => item === document.activeElement);
      if (key === 'Enter' || key === ' ') {
        if (at >= 0 && !event.repeat) choices[at].click();
        return;
      }
      const last = choices.length - 1;
      let next = (at + 1) % choices.length;
      if (key === 'Home') next = 0;
      else if (key === 'End') next = last;
      else if (key === 'ArrowUp') next = at <= 0 ? last : at - 1;
      const item = choices[next];
      item.focus({ preventScroll: true });
      item.scrollIntoView?.({ block: 'nearest', inline: 'nearest' });
    };
    document.addEventListener('pointerdown', outside, true);
    document.addEventListener('focusin', outside);
    document.addEventListener('keydown', keydown, true);
    window.addEventListener('scroll', outside, true);
    window.addEventListener('resize', close);
    window.addEventListener('blur', dismiss);
    return () => {
      document.removeEventListener('pointerdown', outside, true);
      document.removeEventListener('focusin', outside);
      document.removeEventListener('keydown', keydown, true);
      window.removeEventListener('scroll', outside, true);
      window.removeEventListener('resize', close);
      window.removeEventListener('blur', dismiss);
      popEscapeLayer(layer);
    };
  }, [root, items, x, y, close, dismiss, target]);
  return close;
}
