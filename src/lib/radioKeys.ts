import type { KeyboardEvent } from 'react';

/** Native radio navigation for a group of custom button choices. */
export function moveRadioSelection(event: KeyboardEvent<HTMLButtonElement>) {
  if (event.defaultPrevented || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey)
    return;
  const button = event.currentTarget;
  const group = button.parentElement;
  if (
    !group ||
    !['ArrowLeft', 'ArrowUp', 'ArrowRight', 'ArrowDown', 'Home', 'End'].includes(event.key)
  )
    return;
  const choices = Array.from(
    group.querySelectorAll<HTMLButtonElement>(':scope > button[role="radio"]:enabled'),
  );
  const i = choices.indexOf(button);
  if (i < 0) return;
  const count = choices.length;
  const previous = event.key === 'ArrowLeft' || event.key === 'ArrowUp';
  const next =
    event.key === 'Home'
      ? 0
      : event.key === 'End'
        ? count - 1
        : (i + (previous ? -1 : 1) + count) % count;
  event.preventDefault();
  event.stopPropagation();
  if (i === next) return;
  choices[next].focus();
  choices[next].click();
}
