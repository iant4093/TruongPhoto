// @vitest-environment jsdom
import React from 'react';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { UploadModal } from '../src/components/UploadModal';
import { uploadSelection } from '../src/lib/uploadSelection';
import { clearProfileMemory } from '../src/lib/profileCache';
import { useAppStore } from '../src/store/useAppStore';
import { useFeedback } from '../src/store/feedback';

const files = (n: number) => Array.from({ length: n }, (_, i) => new File(['x'], `photo-${i}.jpg`));
const receipt = (n: number) => ({
  uploaded: Array.from({ length: n }, (_, i) => ({ id: String(i) })),
  errors: [],
});
const json = (data: unknown) =>
  new Response(JSON.stringify(data), { headers: { 'Content-Type': 'application/json' } });
const assigned = (init: RequestInit) => (init.body as FormData).getAll('files[]') as File[];
const pending = (signal: AbortSignal) =>
  new Promise<Response>((_, reject) => {
    signal.addEventListener('abort', () => reject(new DOMException('Cancelled', 'AbortError')), {
      once: true,
    });
  });
const useUploads = (respond: (init: RequestInit) => Promise<Response>) => {
  vi.stubGlobal('fetch', async (path: string, init: RequestInit) => {
    if (path === '/api/uploads') return respond(init);
    if (path === '/api/folders') return json({ items: [] });
    if (path === '/api/system/info?compact=true') return json({});
    throw new Error('Unexpected path ' + path);
  });
};

beforeEach(() => {
  vi.stubGlobal('XMLHttpRequest', undefined);
  useAppStore.getState().resetForTest();
});
afterEach(() => {
  useFeedback.getState().clearAll();
  vi.unstubAllGlobals();
});

describe('Upload selection', () => {
  it('bounds multipart forms by file count and bytes without splitting video files', async () => {
    const selection = files(104);
    Object.defineProperty(selection[51], 'size', { value: 500 * 1024 * 1024 });
    const sent: number[] = [];
    useUploads(async (init) => {
      const n = assigned(init).length;
      sent.push(n);
      return json(receipt(n));
    });
    const updates: number[] = [];
    const report = await uploadSelection(selection, new AbortController().signal, (p) =>
      updates.push(p.percent),
    );
    expect(sent).toEqual([50, 1, 1, 50, 2]);
    expect(report).toEqual({
      uploaded: 104,
      errors: [],
      unconfirmed: 0,
      filesToCheck: [],
      unsent: [],
    });
    expect(updates).toEqual([...updates].sort((a, b) => a - b));
    expect(updates.at(-1)).toBe(100);
  });

  it('does not replay a partially confirmed request, including identical filenames', async () => {
    const selection = Array(100).fill(new File(['x'], 'image.jpg'));
    const send = vi.fn(async () => json(receipt(49)));
    useUploads(send);
    const report = await uploadSelection(selection, new AbortController().signal, vi.fn());
    expect(report).toMatchObject({ uploaded: 98, unconfirmed: 2, unsent: [] });
    expect(report.filesToCheck).toEqual(Array(100).fill('image.jpg'));
    expect(send).toHaveBeenCalledTimes(2);
  });

  it('can continue only files beyond an interrupted request and preserves confirmed totals', async () => {
    const batches: string[][] = [];
    useUploads(async (init) => {
      const names = assigned(init).map((f) => f.name);
      batches.push(names);
      if (batches.length === 2) throw new TypeError('Failed to fetch');
      return json(receipt(names.length));
    });
    render(
      <React.StrictMode>
        <UploadModal open initialFiles={files(103)} onClose={() => {}} />
      </React.StrictMode>,
    );
    expect((await screen.findByRole('alert')).textContent).toContain('50 unconfirmed files');
    expect(screen.getByText('50 succeeded')).toBeTruthy();
    expect(screen.getByText('3 not sent')).toBeTruthy();
    expect(screen.queryByText('Upload finished')).toBeNull();
    const reveal = screen.getByRole('button', { name: 'Show files to check (50)' });
    expect(reveal.getAttribute('aria-expanded')).toBe('false');
    fireEvent.click(reveal);
    const names = () =>
      (
        screen.getByRole('textbox', {
          name: 'Files to check in your library',
        }) as HTMLTextAreaElement
      ).value;
    expect(names().split('\n')).toEqual(batches[1]);
    expect(screen.queryByRole('button', { name: 'Select or drop files to upload' })).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Continue with 3 unsent files' }));
    await screen.findByText('53 succeeded');
    expect(screen.getByRole('alert').textContent).toContain('50 unconfirmed files');
    expect(batches.map((b) => b.length)).toEqual([50, 50, 3]);
    expect(batches.at(-1)).toEqual(['photo-100.jpg', 'photo-101.jpg', 'photo-102.jpg']);
    expect(screen.queryByText('3 not sent')).toBeNull();
    expect(names().split('\n')).toEqual(batches[1]);
    fireEvent.click(screen.getByRole('button', { name: 'Hide file names (50)' }));
    expect(screen.queryByRole('textbox')).toBeNull();
  });

  it('shows a cancellation without announcing completion and refreshes the library', async () => {
    let active: AbortSignal | undefined;
    useUploads((init) => {
      active = init.signal!;
      return pending(active);
    });
    const rev = useAppStore.getState().libraryRevision;
    render(<UploadModal open initialFiles={files(51)} onClose={() => {}} />);
    const cancel = await screen.findByRole('button', { name: 'Cancel upload' });
    fireEvent.keyDown(document, { key: 'Tab' });
    expect(document.activeElement).toBe(cancel);
    fireEvent.click(cancel);
    expect(active?.aborted).toBe(true);
    expect((await screen.findByRole('alert')).textContent).toContain('Upload cancelled');
    expect(screen.getByText('1 not sent')).toBeTruthy();
    expect(document.activeElement).toBe(
      screen.getByRole('button', { name: 'Continue with 1 unsent file' }),
    );
    expect(screen.queryByRole('progressbar')).toBeNull();
    expect(screen.queryByText('Upload finished')).toBeNull();
    expect(useAppStore.getState().libraryRevision).toBeGreaterThan(rev);
  });

  it('stops an active XHR on a profile reset and never sends the next batch', async () => {
    const abort = vi.fn();
    const send = vi.fn();
    class FakeXhr {
      upload = {};
      open = vi.fn();
      send = send;
      onabort?: () => void;
      onloadend?: () => void;
      abort() {
        abort();
        this.onabort?.();
        this.onloadend?.();
      }
    }
    vi.stubGlobal('XMLHttpRequest', FakeXhr);
    const view = render(<UploadModal open initialFiles={files(102)} onClose={() => {}} />);
    await waitFor(() => expect(send).toHaveBeenCalledOnce());
    await act(async () => clearProfileMemory());
    expect(abort).toHaveBeenCalledOnce();
    expect(send).toHaveBeenCalledOnce();
    expect(useFeedback.getState().toasts).toHaveLength(0);
    expect(screen.queryByRole('alert')).toBeNull();
    view.unmount();
  });

  it('shows long lists of failed uploads in manageable groups and returns keyboard focus', async () => {
    useUploads(async (init) =>
      json({
        uploaded: [],
        errors: assigned(init).map((f) => ({ filename: f.name, message: 'Could not open file' })),
      }),
    );
    const opener = document.createElement('button');
    document.body.append(opener);
    opener.focus();
    const view = render(<UploadModal open initialFiles={files(42)} onClose={() => {}} />);
    await screen.findByText('42 failed');
    expect(screen.getAllByText('Could not open file')).toHaveLength(20);
    fireEvent.click(screen.getByRole('button', { name: /Show more errors/ }));
    expect(screen.getAllByText('Could not open file')).toHaveLength(40);
    view.rerender(<UploadModal open={false} onClose={() => {}} />);
    expect(document.activeElement).toBe(opener);
    opener.remove();
  });
});
