/** A pointer click may leave focus on the document body in WebKit.
 * Focus the actual trigger before the dialog records where to return. */
export const dialogTriggerProps = {
  'aria-haspopup': 'dialog' as const,
  onClickCapture: (event: { currentTarget: HTMLElement }) => {
    event.currentTarget.focus({ preventScroll: true });
  },
};

/** Bind only while a dialog is open. Re-renders and photo changes must not steal focus. */
export function focusDialog(dialog: HTMLElement | null, initial?: string): () => void {
  const opener = document.activeElement;
  const target = (initial && dialog?.querySelector<HTMLElement>(initial)) || dialog;
  target?.focus({ preventScroll: true });
  return () => {
    if (
      opener instanceof HTMLElement &&
      opener.isConnected &&
      (document.activeElement === document.body || dialog?.contains(document.activeElement))
    ) {
      opener.focus({ preventScroll: true });
    }
  };
}

/** The frontmost layer calls this on Tab. The list can change as forms save or media loads. */
export function cycleDialogTab(event: KeyboardEvent, dialog: HTMLElement | null): void {
  if (
    event.key !== 'Tab' ||
    event.defaultPrevented ||
    !dialog ||
    event.altKey ||
    event.ctrlKey ||
    event.metaKey
  )
    return;
  const controls = Array.from(
    dialog.querySelectorAll<HTMLElement>(
      'a[href], button, input, select, textarea, video[controls], [tabindex], [contenteditable="true"]',
    ),
  ).filter(
    (el) =>
      el.tabIndex >= 0 &&
      !el.matches(':disabled, input[type="hidden"]') &&
      !el.closest('[hidden], [inert], [aria-hidden="true"]') &&
      (el.checkVisibility?.({ visibilityProperty: true }) ??
        getComputedStyle(el).display !== 'none'),
  );
  const first = controls[0];
  const last = controls[controls.length - 1];
  const active = document.activeElement;
  if (!controls.some((c) => c === active) || active === (event.shiftKey ? first : last)) {
    event.preventDefault();
    ((event.shiftKey ? last : first) ?? dialog).focus();
  }
}
