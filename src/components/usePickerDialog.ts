import { useLayoutEffect, useRef } from 'react';
import { cycleDialogTab } from '../lib/dialogFocus';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../lib/escapeStack';

/** Own native modal focus and the Escape layer from open through close. */
export function usePickerDialog(onClose: () => void) {
  const dialog = useRef<HTMLDialogElement>(null);
  const close = useRef<HTMLButtonElement>(null);

  useLayoutEffect(() => {
    const node = dialog.current!;
    const previous = document.activeElement;
    const layer = pushEscapeLayer();
    if (typeof node.showModal === 'function') node.showModal();
    else node.open = true;
    close.current?.focus({ preventScroll: true });
    const onKey = (event: KeyboardEvent) => {
      if (!isTopEscapeLayer(layer) || event.isComposing) return;
      cycleDialogTab(event, node);
      if (event.key !== 'Escape') return;
      event.preventDefault();
      event.stopImmediatePropagation();
      onClose();
    };
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('keydown', onKey, true);
      popEscapeLayer(layer);
      node.close?.();
      if (previous instanceof HTMLElement && previous.isConnected)
        previous.focus({ preventScroll: true });
    };
  }, [onClose]);
  return { dialog, close };
}
