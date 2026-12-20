import React, { useEffect, useRef } from 'react';
import type { PlaybackInfo } from '../types/api';
import { isTauri } from '../lib/tauri';

export interface VideoPlayerProps {
  playback: PlaybackInfo;
  posterUrl?: string;
  autoPlay?: boolean;
  initialTimestampSec?: number | null;
  className?: string;
}

export const VideoPlayer: React.FC<VideoPlayerProps> = ({
  playback,
  posterUrl,
  autoPlay = false,
  initialTimestampSec = null,
  className,
}) => {
  const videoRef = useRef<HTMLVideoElement | null>(null);

  const targetTimestampSec =
    typeof initialTimestampSec === 'number' &&
    Number.isFinite(initialTimestampSec) &&
    initialTimestampSec > 0
      ? initialTimestampSec
      : null;

  useEffect(() => {
    const video = videoRef.current;
    if (!video) {
      return;
    }

    let didSeek = false;
    const seekToInitial = () => {
      if (didSeek || targetTimestampSec === null) return;
      didSeek = true;
      try {
        video.currentTime = targetTimestampSec;
      } catch {
        // Ignore seek errors before media is seekable
      }
    };

    const releaseVideoMedia = () => {
      if (typeof navigator !== 'undefined' && /jsdom/i.test(navigator.userAgent)) return;
      try {
        video.pause();
        video.removeAttribute('src');
        video.load();
      } catch {
        // Ignore cleanup errors on detached media elements
      }
    };

    const onLoadedMetadata = () => {
      seekToInitial();
    };

    if (playback.mode !== 'hls' || !playback.hls_url) {
      if (targetTimestampSec !== null) {
        if (video.readyState >= 1) {
          seekToInitial();
        } else {
          video.addEventListener('loadedmetadata', onLoadedMetadata, { once: true });
        }
      }
      return () => {
        video.removeEventListener('loadedmetadata', onLoadedMetadata);
        releaseVideoMedia();
      };
    }

    const hlsUrl = playback.hls_url;
    const canPlayNativeHls = video.canPlayType('application/vnd.apple.mpegurl') !== '';
    // Apple devices (Safari, iPhone, the macOS app) get the built-in HLS player, because only
    // it can be sent to a TV with AirPlay; hls.js streams can't. Everywhere else hls.js plays it.
    const airPlayCapable =
      typeof window !== 'undefined' && 'WebKitPlaybackTargetAvailabilityEvent' in window;
    const mseAvailable =
      typeof window !== 'undefined' && ('MediaSource' in window || 'ManagedMediaSource' in window);

    if (canPlayNativeHls && (airPlayCapable || !mseAvailable)) {
      // The first play of a long video waits while the server converts it, and the built-in
      // player gives up on a slow playlist. Wait for the playlist here first (the server keeps
      // converting between tries), then hand the ready playlist to the player.
      const abort = new AbortController();
      let cancelled = false;
      const startNative = () => {
        if (cancelled) return;
        if (targetTimestampSec !== null) {
          video.addEventListener('loadedmetadata', onLoadedMetadata, { once: true });
        }
        video.src = hlsUrl;
        if (autoPlay) {
          void video.play().catch(() => {});
        }
      };
      const waitForPlaylist = async () => {
        const deadline = Date.now() + 20 * 60 * 1000;
        while (!cancelled && Date.now() < deadline) {
          try {
            const res = await fetch(hlsUrl, { credentials: 'include', signal: abort.signal });
            // Only a dropped or timed-out wait is tried again; any other answer (a failed
            // conversion included, which a retry would only start over) goes to the player.
            if (res.status !== 502 && res.status !== 503 && res.status !== 504) return;
          } catch {
            if (cancelled) return;
          }
          await new Promise((resolve) => setTimeout(resolve, 2000));
        }
      };
      void waitForPlaylist().then(startNative);
      return () => {
        cancelled = true;
        abort.abort();
        video.removeEventListener('loadedmetadata', onLoadedMetadata);
        releaseVideoMedia();
      };
    }

    // hls.js (~400 KB) loads the first time a streamed video plays.
    if (mseAvailable) {
      let cancelled = false;
      let hls: import('hls.js').default | null = null;
      // Without hls.js: the built-in HLS player if there is one, else the original file.
      const playWithoutHlsJs = () => {
        const src = canPlayNativeHls ? hlsUrl : playback.direct_url;
        if (!src) return;
        if (targetTimestampSec !== null) {
          video.addEventListener('loadedmetadata', onLoadedMetadata, { once: true });
        }
        video.src = src;
        if (autoPlay) {
          void video.play().catch(() => {});
        }
      };
      void import('hls.js')
        .then(({ default: Hls }) => {
          if (cancelled) return;
          if (!Hls.isSupported()) {
            playWithoutHlsJs();
            return;
          }
          const player = new Hls({
            xhrSetup: (xhr) => {
              xhr.withCredentials = true;
            },
            // The first play of a long video waits while the server converts it (minutes for
            // a 4K clip without a hardware encoder): keep waiting instead of giving up after 20 s.
            manifestLoadPolicy: {
              default: {
                maxTimeToFirstByteMs: Infinity,
                maxLoadTimeMs: 20 * 60 * 1000,
                timeoutRetry: { maxNumRetry: 1, retryDelayMs: 0, maxRetryDelayMs: 0 },
                errorRetry: { maxNumRetry: 1, retryDelayMs: 1000, maxRetryDelayMs: 8000 },
              },
            },
          });
          hls = player;
          if (targetTimestampSec !== null) {
            video.addEventListener('loadedmetadata', onLoadedMetadata, { once: true });
          }
          player.loadSource(hlsUrl);
          player.attachMedia(video);
          let recoveryAttempts = 0;
          player.on(Hls.Events.ERROR, (_event, data) => {
            if (!data.fatal) return;
            if (recoveryAttempts < 2) {
              recoveryAttempts += 1;
              if (data.type === Hls.ErrorTypes.NETWORK_ERROR) {
                player.startLoad();
                return;
              }
              if (data.type === Hls.ErrorTypes.MEDIA_ERROR) {
                player.recoverMediaError();
                return;
              }
            }
            player.destroy();
            hls = null;
            playWithoutHlsJs();
          });
          player.on(Hls.Events.MANIFEST_PARSED, () => {
            if (targetTimestampSec !== null && video.readyState >= 1) {
              seekToInitial();
            } else if (targetTimestampSec !== null) {
              try {
                video.currentTime = targetTimestampSec;
                didSeek = true;
              } catch {
                // Will seek on loadedmetadata once init segment parses
              }
            }
            if (autoPlay) {
              void video.play().catch(() => {});
            }
          });
        })
        .catch(() => {
          // The streaming library could not load (offline, or files changed by an update).
          if (cancelled) return;
          playWithoutHlsJs();
        });
      return () => {
        cancelled = true;
        video.removeEventListener('loadedmetadata', onLoadedMetadata);
        hls?.destroy();
        releaseVideoMedia();
      };
    }

    if (playback.direct_url) {
      if (targetTimestampSec !== null) {
        video.addEventListener('loadedmetadata', onLoadedMetadata, { once: true });
      }
      video.src = playback.direct_url;
      if (video.readyState >= 1) {
        seekToInitial();
      }
      return () => {
        video.removeEventListener('loadedmetadata', onLoadedMetadata);
        video.pause();
        video.removeAttribute('src');
        video.load();
      };
    }

    return undefined;
  }, [playback.mode, playback.hls_url, playback.direct_url, autoPlay, targetTimestampSec]);

  // A window closed to the tray (or a phone tab in the background) keeps playing sound
  // otherwise. Picture in picture and AirPlay are left alone, since those are watched elsewhere.
  useEffect(() => {
    const onVisibilityChange = () => {
      const video = videoRef.current;
      if (!document.hidden || !video || video.paused) return;
      if (document.pictureInPictureElement === video) return;
      const webkit = video as HTMLVideoElement & {
        webkitCurrentPlaybackTargetIsWireless?: boolean;
        webkitPresentationMode?: string;
      };
      if (webkit.webkitCurrentPlaybackTargetIsWireless) return;
      if (webkit.webkitPresentationMode === 'picture-in-picture') return;
      if (!isTauri()) {
        // Phone browsers: a tab in the background. Desktop browsers count a covered or
        // minimized window as hidden too, and someone may be listening there.
        if (window.matchMedia?.('(pointer: coarse)').matches) video.pause();
        return;
      }
      // The desktop window also counts as hidden when another window covers it (Mac) or it is
      // minimized; only a window closed to the tray stops the sound.
      void import('@tauri-apps/api/window')
        .then(({ getCurrentWindow }) => getCurrentWindow().isVisible())
        .then((visible) => {
          if (!visible && document.hidden) video.pause();
        })
        .catch(() => {});
    };
    document.addEventListener('visibilitychange', onVisibilityChange);
    // Windows doesn't report a window hidden to the tray as hidden, so the app says so itself.
    let cancelled = false;
    let unlisten: (() => void) | undefined;
    if (isTauri()) {
      void import('@tauri-apps/api/event')
        .then(({ listen }) =>
          listen('main-window-hidden', () => {
            const video = videoRef.current;
            if (!video || video.paused || document.pictureInPictureElement === video) return;
            video.pause();
          }),
        )
        .then((fn) => {
          if (cancelled) fn();
          else unlisten = fn;
        })
        .catch(() => {});
    }
    return () => {
      cancelled = true;
      unlisten?.();
      document.removeEventListener('visibilitychange', onVisibilityChange);
    };
  }, []);

  const directSrc =
    playback.mode === 'direct' ? (playback.direct_url ?? playback.original_url) : undefined;

  return (
    <video
      ref={videoRef}
      src={directSrc}
      poster={posterUrl}
      controls
      playsInline
      x-webkit-airplay="allow"
      autoPlay={autoPlay}
      className={className}
    />
  );
};
