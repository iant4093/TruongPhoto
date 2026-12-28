// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { ContextMenuHost } from '../src/components/ContextMenu';
import { openContextMenu, PhotoMenuHost, useContextMenuStore } from '../src/components/PhotoMenu';

afterEach(() => {
  cleanup();
  useContextMenuStore.getState().close();
});

describe.each(['photo', 'desktop'])('%s context actions', (kind) => {
  function setup(withFocus = true) {
    const run = vi.fn();
    const entries = [
      { label: 'Open', run },
      { label: 'Unavailable', run, disabled: true },
      { label: 'Details', run },
    ];
    render(
      <>
        {kind === 'photo' ? <PhotoMenuHost /> : <ContextMenuHost appItems={() => entries} />}
        <button
          type="button"
          onContextMenu={
            kind === 'photo'
              ? (e) =>
                  openContextMenu(
                    e,
                    entries.map((item) => ({
                      ...item,
                      id: item.label,
                      onSelect: run,
                    })),
                  )
              : undefined
          }
        >
          <span>Photo</span>
        </button>
      </>,
    );
    const opener = screen.getByRole('button', { name: 'Photo' });
    if (withFocus) opener.focus();
    fireEvent.contextMenu(screen.getByText('Photo'), { clientX: 235, clientY: 110 });
    return { run, opener, menu: screen.getByRole('menu') };
  }

  it('moves actual focus, skips disabled items and runs the chosen action just once', () => {
    const { run, opener, menu } = setup();
    expect(document.activeElement).toBe(menu);
    fireEvent.keyDown(menu, { key: 'ArrowUp' });
    expect(document.activeElement?.textContent).toBe('Details');
    fireEvent.keyDown(menu, { key: 'ArrowDown' });
    expect(document.activeElement?.textContent).toBe('Open');
    fireEvent.keyDown(menu, { key: 'ArrowDown' });
    expect(document.activeElement?.textContent).toBe('Details');
    fireEvent.keyDown(menu, { key: 'Home' });
    expect(document.activeElement?.textContent).toBe('Open');
    fireEvent.keyDown(menu, { key: 'Enter' });
    expect(run).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole('menu')).toBeNull();
    expect(document.activeElement).toBe(opener);
  });

  it('returns to the clicked control if the browser blurred it before opening the menu', () => {
    const { opener, menu } = setup(false);
    fireEvent.keyDown(menu, { key: 'Escape' });
    expect(document.activeElement).toBe(opener);
    expect(useContextMenuStore.getState().target).toBeNull();
  });

  it('allows scrolling in a short viewport and restores focus on Escape', () => {
    const { run, menu, opener } = setup();
    fireEvent.keyDown(menu, { key: 'End' });
    fireEvent.scroll(menu);
    expect(document.activeElement?.textContent).toBe('Details');
    fireEvent.keyDown(menu, { key: 'Escape' });
    expect(document.activeElement).toBe(opener);
    expect(run).not.toHaveBeenCalled();
    expect(screen.queryByRole('menu')).toBeNull();
  });
});
