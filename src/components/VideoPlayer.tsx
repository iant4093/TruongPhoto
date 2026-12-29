import React, { useEffect, useRef, useState } from 'react';
import { Play } from 'lucide-react';
import type { PlaybackInfo } from '../types/api';
import { desktopWindowHidden, observeVisibilitySignals } from '../lib/pageVisibility';
import { isTauri } from '../lib/tauri';

export interface VideoPlayerProps {
  playback: PlaybackInfo;
  posterUrl?: string;
  autoPlay?: boolean;
  initialTimestampSec?: number | null;
  className?: string;
}

const CONVERSION_WAIT_MS = 20 * 60 * 1000;

function shouldPause(video: HTMLVideoElement): boolean {
  if (document.pictureInPictureElement === video) return false;
  const webkit = video as HTMLVideoElement & {
    webkitCurrentPlaybackTargetIsWireless?: boolean;
    webkitPresentationMode?: string;
  };
  if (
    webkit.webkitCurrentPlaybackTargetIsWireless ||
    webkit.webkitPresentationMode === 'picture-in-picture'
  )
    return false;

  // Keep playing in covered desktop windows. A close to the tray is a separate signal,
  // including on Windows where document.hidden can stay false.
  return (
    desktopWindowHidden() ||
    (document.hidden && !isTauri() && !!window.matchMedia?.('(pointer: coarse)').matches)
  );
}

// Remount the controls on a new movie. A previous play request must never opt the next
// video into a potentially multi-minute server conversion.
export const VideoPlayer: React.FC<VideoPlayerProps> = (props) => {
  const { mode, hls_url, direct_url, original_url } = props.playback;
  return <VideoSource key={JSON.stringify([mode, hls_url, direct_url, original_url])} {...props} />;
};

const VideoSource: React.FC<VideoPlayerProps> = ({
  playback,
  posterUrl,
  autoPlay = false,
  initialTimestampSec = null,
  className,
}) => {
  const videoRef = useRef<HTMLVideoElement | null>(null);
  const hlsUrl = playback.mode === 'hls' ? playback.hls_url : null;
  const directUrl =
    playback.direct_url ?? (playback.mode === 'direct' ? playback.original_url : null);
  const [attempt, setAttempt] = useState(0);
  const [failed, setFailed] = useState(false);
  const [preparing, setPreparing] = useState(false);
  const wantsPlay = autoPlay || attempt > 0;
  const waitingForPlay = !!hlsUrl && !wantsPlay;
  const startSec =
    typeof initialTimestampSec === 'number' &&
    Number.isFinite(initialTimestampSec) &&
    initialTimestampSec > 0
      ? initialTimestampSec
      : null;

  useEffect(() => {
    const video = videoRef.current;
    if (!video || waitingForPlay) return;

    let cancelled = false;
    let activePlayer: import('hls.js').default | null = null;
    const abort = new AbortController();
    let retryWait: number | undefined;
    let startupDeadline: number | undefined;
    let pauseRequested = shouldPause(video);
    let prepareTimer: number | undefined;

    const handleHidden = () => {
      if (shouldPause(video)) {
        pauseRequested = true;
        if (!video.paused) video.pause();
      }
    };
    const unobserve = observeVisibilitySignals(handleHidden);
    const tryPlaying = () => {
      if (wantsPlay && !pauseRequested && !cancelled && !shouldPause(video)) {
        // A slow conversion can outlive the user gesture on iOS. Keep native Play available.
        void video.play().catch(() => {});
      }
    };
    const clearWaiting = () => {
      window.clearTimeout(prepareTimer);
      window.clearTimeout(startupDeadline);
      window.clearTimeout(retryWait);
    };
    const ready = () => {
      clearWaiting();
      if (!cancelled) setPreparing(false);
    };
    const seek = () => {
      if (startSec !== null) {
        try {
          video.currentTime = startSec;
        } catch {
          // A stream without a seekable range can still play from the beginning.
        }
      }
    };
    const detach = () => {
      if (cancelled) return;
      cancelled = true;
      clearWaiting();
      abort.abort();
      unobserve();
      video.removeEventListener('play', handleHidden);
      video.removeEventListener('loadedmetadata', seek);
      video.removeEventListener('loadedmetadata', ready);
      video.removeEventListener('error', fail);
      activePlayer?.destroy();
      const simulated = /jsdom/i.test(navigator.userAgent);
      if (!simulated) video.pause();
      video.removeAttribute('src');
      if (!simulated) video.load();
    };
    function fail() {
      if (cancelled) return;
      detach();
      setPreparing(false);
      setFailed(true);
    }
    const playNative = (url: string | null) => {
      if (cancelled) return;
      if (!url) return fail();
      video.addEventListener('error', fail);
      video.src = url;
      tryPlaying();
    };
    video.addEventListener('play', handleHidden);
    video.addEventListener('loadedmetadata', seek, { once: true });
    video.addEventListener('loadedmetadata', ready, { once: true });

    if (!hlsUrl) {
      // Assign and detach in the same effect. Changing a search timestamp or a StrictMode
      // remount otherwise removes a src that React has already committed.
      playNative(directUrl);
      return detach;
    }

    prepareTimer = window.setTimeout(() => setPreparing(true), 700);
    startupDeadline = window.setTimeout(fail, CONVERSION_WAIT_MS);
    const native = !!video.canPlayType('application/vnd.apple.mpegurl');
    const airplay = 'WebKitPlaybackTargetAvailabilityEvent' in window;
    const mse = 'MediaSource' in window || 'ManagedMediaSource' in window;

    // Native players can time out well before the server finishes the first conversion.
    // Wait for a playlist, retrying only transient gateway errors and interrupted requests.
    const waitForNative = async () => {
      while (!cancelled) {
        try {
          const res = await fetch(hlsUrl, { credentials: 'include', signal: abort.signal });
          void res.body?.cancel().catch(() => {});
          if (res.ok) return playNative(hlsUrl);
          if (![502, 503, 504].includes(res.status)) return fail();
        } catch {
          if (cancelled) return;
        }
        await new Promise<void>((resolve) => {
          retryWait = window.setTimeout(resolve, 2000);
        });
      }
    };
    const fallback = () => {
      if (cancelled) return;
      activePlayer?.destroy();
      activePlayer = null;
      if (native) void waitForNative();
      else playNative(directUrl);
    };
    if (!mse || (native && airplay)) {
      fallback();
      return detach;
    }

    void import('hls.js')
      .then(({ default: Hls }) => {
        if (cancelled) return;
        if (!Hls.isSupported()) return fallback();
        const player = new Hls({
          xhrSetup: (xhr) => {
            xhr.withCredentials = true;
          },
          // Bound the media kept behind the playhead, even during long recordings.
          backBufferLength: 15,
          maxMaxBufferLength: 60,
          startPosition: startSec ?? -1,
          manifestLoadPolicy: {
            default: {
              maxTimeToFirstByteMs: Infinity,
              maxLoadTimeMs: CONVERSION_WAIT_MS,
              timeoutRetry: { maxNumRetry: 1, retryDelayMs: 0, maxRetryDelayMs: 0 },
              errorRetry: { maxNumRetry: 1, retryDelayMs: 1000, maxRetryDelayMs: 8000 },
            },
          },
        });
        activePlayer = player;
        let recoveryAttempts = 0;
        let parsed = false;
        player.on(Hls.Events.ERROR, (_event, data) => {
          if (cancelled || player !== activePlayer || !data.fatal) return;
          // startLoad can only retry segments after the manifest has been parsed.
          if (parsed && recoveryAttempts < 2) {
            recoveryAttempts += 1;
            if (data.type === Hls.ErrorTypes.NETWORK_ERROR) {
              player.startLoad(video.currentTime);
              return;
            }
            if (data.type === Hls.ErrorTypes.MEDIA_ERROR) {
              player.recoverMediaError();
              return;
            }
          }
          fallback();
        });
        player.on(Hls.Events.MANIFEST_PARSED, () => {
          if (cancelled || player !== activePlayer || parsed) return;
          parsed = true;
          tryPlaying();
        });
        player.attachMedia(video);
        player.loadSource(hlsUrl);
      })
      .catch(fallback);
    return detach;
  }, [hlsUrl, directUrl, wantsPlay, waitingForPlay, attempt, startSec]);

  const requestPlay = () => {
    setFailed(false);
    setAttempt((n) => n + 1);
    videoRef.current?.focus({ preventScroll: true });
  };

  return (
    <>
      <video
        ref={videoRef}
        poster={posterUrl}
        preload="metadata"
        controls={!waitingForPlay && !failed}
        playsInline
        x-webkit-airplay="allow"
        className={className}
        tabIndex={waitingForPlay || failed ? -1 : 0}
      />
      {waitingForPlay ? (
        <button
          type="button"
          data-video-start
          className="lightbox-video-play"
          onClick={requestPlay}
          aria-label="Play video"
        >
          <Play size={28} fill="currentColor" aria-hidden="true" />
        </button>
      ) : failed ? (
        <div className="lightbox-recovery is-video">
          <span role="alert">This video couldn’t play. Try again or download the original.</span>
          <button className="button" data-video-start type="button" onClick={requestPlay}>
            Retry video
          </button>
        </div>
      ) : preparing ? (
        <div className="lightbox-recovery is-video" role="status">
          Preparing video… Long videos can take a few minutes.
        </div>
      ) : null}
    </>
  );
};
