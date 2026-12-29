// @vitest-environment jsdom
import { StrictMode } from 'react';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { VideoPlayer } from '../src/components/VideoPlayer';
import { setDesktopHidden } from '../src/lib/pageVisibility';
import type { PlaybackInfo } from '../src/types/api';

const file: PlaybackInfo = {
  mode: 'direct',
  direct_url: null,
  original_url: '/original.mp4',
  preview_url: '/poster',
  thumb_url: '/thumb',
  hls_url: null,
  live_video_url: null,
  has_raw: false,
};
const stream: PlaybackInfo = { ...file, mode: 'hls', hls_url: '/clip/index.m3u8' };
const nativePlayer = () => {
  vi.spyOn(HTMLMediaElement.prototype, 'canPlayType').mockReturnValue('probably');
  vi.stubGlobal('WebKitPlaybackTargetAvailabilityEvent', class {});
  return vi.spyOn(HTMLMediaElement.prototype, 'play').mockResolvedValue();
};
const start = () => fireEvent.click(screen.getByRole('button', { name: 'Play video' }));

afterEach(() => {
  cleanup();
  setDesktopHidden(false);
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe('Video playback', () => {
  it('keeps the direct source across effect cleanup, seeks and restores playback on retry', () => {
    const renderFile = (time: number) => (
      <StrictMode>
        <VideoPlayer playback={file} initialTimestampSec={time} />
      </StrictMode>
    );
    const { container, rerender, unmount } = render(renderFile(4));
    const video = container.querySelector('video')!;
    expect(video.getAttribute('src')).toBe('/original.mp4');
    expect(video.preload).toBe('metadata');
    rerender(renderFile(13));
    expect(video.getAttribute('src')).toBe('/original.mp4');
    fireEvent.loadedMetadata(video);
    expect(video.currentTime).toBe(13);
    fireEvent.error(video);
    expect(screen.getByRole('alert').textContent).toContain('video');
    expect(video.hasAttribute('src')).toBe(false);
    const play = vi.spyOn(video, 'play').mockResolvedValue();
    fireEvent.click(screen.getByRole('button', { name: 'Retry video' }));
    expect(play).toHaveBeenCalledOnce();
    expect(video.getAttribute('src')).toBe('/original.mp4');
    expect(screen.queryByRole('alert')).toBeNull();
    unmount();
    expect(video.hasAttribute('src')).toBe(false);
  });

  it('does not start conversion on browse, releases the previous request and ignores its late result', async () => {
    const play = nativePlayer();
    let finish!: (r: Response) => void;
    const request = vi.fn(
      (_path: string, _init: RequestInit) =>
        new Promise<Response>((r) => {
          finish = r;
        }),
    );
    vi.stubGlobal('fetch', request);
    const { container, rerender } = render(<VideoPlayer playback={stream} />);
    expect(request).not.toHaveBeenCalled();
    const video = container.querySelector('video')!;
    expect(video.hasAttribute('src')).toBe(false);
    start();
    expect(request).toHaveBeenCalledOnce();
    const signal = request.mock.calls[0][1].signal!;
    expect(signal.aborted).toBe(false);
    rerender(<VideoPlayer playback={{ ...stream, hls_url: '/other.m3u8' }} />);
    expect(signal.aborted).toBe(true);
    await act(async () => finish(new Response('playlist')));
    expect(request).toHaveBeenCalledOnce();
    expect(play).not.toHaveBeenCalled();
    expect(video.hasAttribute('src')).toBe(false);
    expect(screen.getByRole('button', { name: 'Play video' })).toBeTruthy();
  });

  it('bounds an unresponsive playlist wait and clears retry timers on navigation', async () => {
    vi.useFakeTimers();
    nativePlayer();
    const request = vi.fn((_path: string, _init: RequestInit) => new Promise<Response>(() => {}));
    vi.stubGlobal('fetch', request);
    const { unmount } = render(<VideoPlayer playback={stream} />);
    start();
    await act(async () => vi.advanceTimersByTimeAsync(800));
    expect(screen.getByRole('status').textContent).toContain('Preparing video');
    await act(async () => vi.advanceTimersByTimeAsync(20 * 60 * 1000));
    expect(request.mock.calls[0][1].signal?.aborted).toBe(true);
    expect(screen.getByRole('alert')).toBeTruthy();
    request.mockResolvedValueOnce(new Response(null, { status: 503 }));
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Retry video' }));
    });
    unmount();
    await vi.advanceTimersByTimeAsync(10_000);
    expect(request).toHaveBeenCalledTimes(2);
  });

  it('surfaces a conversion failure immediately and never starts a delayed reply in the tray', async () => {
    const play = nativePlayer();
    const request = vi
      .fn()
      .mockResolvedValueOnce(new Response(null, { status: 404 }))
      .mockResolvedValueOnce(new Response(null, { status: 200 }));
    vi.stubGlobal('fetch', request);
    const { container } = render(<VideoPlayer playback={stream} />);
    await act(async () => {
      start();
    });
    expect(screen.getByRole('alert')).toBeTruthy();
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Retry video' }));
      setDesktopHidden(true);
    });
    const video = container.querySelector('video')!;
    expect(video.getAttribute('src')).toBe(stream.hls_url);
    expect(play).not.toHaveBeenCalled();
    setDesktopHidden(false);
    expect(video.controls).toBe(true);
    expect(play).not.toHaveBeenCalled();
  });

  it('pauses on tray close while already covered, respecting external playback', () => {
    const { container } = render(<VideoPlayer playback={file} />);
    const video = container.querySelector('video')!;
    const pause = vi.spyOn(video, 'pause').mockImplementation(() => {});
    vi.spyOn(video, 'paused', 'get').mockReturnValue(false);
    vi.spyOn(document, 'hidden', 'get').mockReturnValue(true);
    document.dispatchEvent(new Event('visibilitychange'));
    expect(pause).not.toHaveBeenCalled();
    setDesktopHidden(true);
    expect(pause).toHaveBeenCalledOnce();
    setDesktopHidden(false);
    Object.assign(video, { webkitCurrentPlaybackTargetIsWireless: true });
    setDesktopHidden(true);
    expect(pause).toHaveBeenCalledOnce();
  });
});
