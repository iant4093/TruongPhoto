// @vitest-environment jsdom
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { AlbumsView } from '../src/components/views/AlbumsView';
import { ApiClientError } from '../src/lib/api';
import { useAppStore } from '../src/store/useAppStore';

const { list, detail, remove, play } = vi.hoisted(() => ({
  list: vi.fn(),
  detail: vi.fn(),
  remove: vi.fn(),
  play: vi.fn(),
}));
vi.mock('../src/components/SmartAlbums', () => ({ SmartAlbumsSection: () => null }));
vi.mock('../src/components/Slideshow', () => ({ playSlideshow: play }));
vi.mock('../src/lib/api', async (original) => ({
  ...(await original<typeof import('../src/lib/api')>()),
  listAlbums: list,
  getAlbumDetail: detail,
  removeAlbumAssets: remove,
}));

const album = (title: string) => ({
  title,
  id: title,
  asset_count: 2,
  updated_at_ms: 1,
  owner_user_id: 'admin',
});
const grid = (title: string) => ({
  album: album(title),
  permission: 'owner',
  shares: [],
  layout: {
    total_count: 2,
    ids: [title + '1', title + '2'],
    titles: { 0: title + ' photo', 1: title + ' video' },
    capture_at_ms: [1700000000000, 1700000000001],
    aspect_ratios: [1, 1.3],
    kinds: [0, 1],
    kind_names: ['photo', 'video'],
    flags: [0, 0],
    stack_counts: [1, 1],
    durations_ms: { 1: 5000 },
  },
});
const back = () => fireEvent.click(screen.getByRole('button', { name: 'Back to Albums' }));

describe('album navigation', () => {
  beforeEach(() => {
    list.mockReset().mockResolvedValue({ items: [album('Spring'), album('Fall')] });
    detail.mockReset().mockImplementation(async (title: string) => grid(title));
    remove.mockReset();
    play.mockReset();
    useAppStore.setState({
      user: {
        id: 'admin',
        username: 'admin',
        display_name: 'Admin',
        role: 'admin',
        avatar_color: '#444444',
      },
      initialized: true,
      authenticated: true,
      searchActive: false,
      searchQuery: '',
      libraryRevision: 0,
    });
  });

  it('cancels an old read on Back, restores focus and isolates the next album', async () => {
    let complete!: (data: ReturnType<typeof grid>) => void;
    detail.mockReturnValueOnce(
      new Promise((resolve) => {
        complete = resolve;
      }),
    );
    render(<AlbumsView />);
    fireEvent.click(await screen.findByText('Spring'));
    const signal = detail.mock.calls[0][1];
    expect(signal.aborted).toBe(false);
    back();
    expect(signal.aborted).toBe(true);
    expect(document.activeElement).toBe(screen.getByText('Spring').closest('button'));
    fireEvent.click(screen.getByText('Fall'));
    await screen.findByRole('button', { name: 'Fall photo' });
    await act(async () => complete(grid('Spring')));
    expect(screen.queryByRole('button', { name: 'Spring photo' })).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Slideshow' }));
    expect(play).toHaveBeenCalledWith(['Fall1'], 'Fall');
  });

  it('does not reload a previous album over the new one when a removal finishes', async () => {
    let complete!: (data: { removed_count: number }) => void;
    remove.mockReturnValueOnce(
      new Promise((resolve) => {
        complete = resolve;
      }),
    );
    render(<AlbumsView />);
    fireEvent.click(await screen.findByText('Spring'));
    fireEvent.click((await screen.findAllByRole('button', { name: 'Select item' }))[0]);
    fireEvent.click(screen.getByRole('button', { name: 'Remove from Album' }));
    expect(remove).toHaveBeenCalledWith('Spring', ['Spring1']);
    back();
    fireEvent.click(screen.getByText('Fall'));
    await screen.findByRole('button', { name: 'Fall photo' });
    await act(async () => complete({ removed_count: 1 }));
    expect(detail).toHaveBeenCalledTimes(2);
    expect(list).toHaveBeenCalledTimes(2);
    expect(screen.getByRole('button', { name: 'Fall photo' })).toBeTruthy();
  });

  it('drops revoked detail and lets a failed refresh be retried', async () => {
    render(<AlbumsView />);
    fireEvent.click(await screen.findByText('Spring'));
    await screen.findByRole('button', { name: 'Spring photo' });
    detail.mockRejectedValueOnce(new ApiClientError(404, 'not_found', 'Album unavailable'));
    await act(async () => {
      useAppStore.setState({ libraryRevision: 1 });
    });
    await waitFor(() => expect(screen.queryByRole('button', { name: 'Spring photo' })).toBeNull());
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    expect(await screen.findByRole('button', { name: 'Spring photo' })).toBeTruthy();
  });

  it('also opens photos returned by an older server', async () => {
    detail.mockResolvedValueOnce({
      album: { ...album('Spring'), asset_count: 1 },
      permission: 'view',
      shares: [],
      assets: [
        {
          id: 'old',
          kind: 'photo',
          capture_at_ms: 1700000000000,
          aspect_ratio: 1,
          title: 'Legacy photo',
        },
      ],
    });
    render(<AlbumsView />);
    fireEvent.click(await screen.findByText('Spring'));
    expect(await screen.findByRole('button', { name: 'Legacy photo' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Edit Album' })).toBeNull();
  });
});
