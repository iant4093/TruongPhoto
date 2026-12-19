import React, { useEffect, useState } from 'react';
import { Check, Copy, Link2, Link2Off } from 'lucide-react';
import {
  createAlbumLink,
  deleteAlbumLink,
  getAlbumLink,
  systemQrUrl,
  updateAlbumLink,
} from '../lib/api';
import { confirmAction, notifyError, notifySuccess } from '../store/feedback';
import { useAppStore } from '../store/useAppStore';
import { copyToClipboard } from '../lib/tauri';
import { useDoneFlash } from '../lib/motion';
import { Dropdown } from './Dropdown';

/**
 * Preference for a network address guests can reach: home routers (192.168.x, except
 * VirtualBox's 192.168.56.x), then 10.x, then 172.16-31.x (often WSL/Hyper-V adapters), then
 * anything else (Tailscale 100.x addresses only work for your own devices).
 */
function addressRank(url: string): number {
  if (/^https?:\/\/192\.168\.56\./.test(url)) return 3;
  if (/^https?:\/\/192\.168\./.test(url)) return 0;
  if (/^https?:\/\/10\./.test(url)) return 1;
  if (/^https?:\/\/172\.(1[6-9]|2\d|3[01])\./.test(url)) return 2;
  return 4;
}

/** Network addresses of this library, most likely reachable first. */
function shareBaseUrls(lanUrls: string[] | undefined): string[] {
  const urls = (lanUrls ?? [])
    .filter((u) => /^https?:\/\//.test(u))
    .map((u) => u.replace(/\/+$/, ''))
    .sort((a, b) => addressRank(a) - addressRank(b));
  if (urls.length > 0) return urls;
  // In a browser on the network the page's own address works; the desktop app's internal
  // address (tauri.localhost) is not reachable from other devices.
  if (
    typeof window !== 'undefined' &&
    /^https?:/.test(window.location.protocol) &&
    !/tauri\.localhost$/.test(window.location.hostname)
  ) {
    return [window.location.origin];
  }
  return [];
}

/** "Share by link" controls inside the album Share dialog (owner or admin only). */
export const AlbumLinkSection: React.FC<{ albumId: string }> = ({ albumId }) => {
  const systemLanUrls = useAppStore((s) => s.systemInfo?.lan_urls);
  // The link response carries this computer's network addresses for anyone allowed to share
  // (system info only lists them for administrators).
  const [linkLanUrls, setLinkLanUrls] = useState<string[]>([]);
  const lanUrls = linkLanUrls.length > 0 ? linkLanUrls : systemLanUrls;
  const [token, setToken] = useState<string | null>(null);
  const [expiresAt, setExpiresAt] = useState<number | null>(null);
  const [allowDownload, setAllowDownload] = useState(false);
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    let cancelled = false;
    getAlbumLink(albumId)
      .then((res) => {
        if (cancelled) return;
        setToken(res.token ?? null);
        setLinkLanUrls(Array.isArray(res.lan_urls) ? res.lan_urls : []);
        setExpiresAt(res.expires_at_ms ?? null);
        setAllowDownload(Boolean(res.allow_download));
      })
      .catch(() => {})
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [albumId]);

  const bases = shareBaseUrls(lanUrls);
  const [chosenBase, setChosenBase] = useState<string | null>(null);
  const base = chosenBase && bases.includes(chosenBase) ? chosenBase : bases[0];
  const url = token && base ? `${base}/s/${token}` : null;

  const create = async () => {
    setBusy(true);
    try {
      const res = await createAlbumLink(albumId);
      setToken(res.token ?? null);
    } catch (err) {
      notifyError(err, 'Could not create a link');
    } finally {
      setBusy(false);
    }
  };

  const stop = async () => {
    const confirmed = await confirmAction(
      'Stop sharing this link?',
      'Stop sharing',
      'Anyone who has the link will no longer be able to open the album.',
    );
    if (!confirmed) return;
    setBusy(true);
    try {
      await deleteAlbumLink(albumId);
      setToken(null);
      setExpiresAt(null);
      setAllowDownload(false);
      notifySuccess('Link turned off');
    } catch (err) {
      notifyError(err, 'Could not turn off the link');
    } finally {
      setBusy(false);
    }
  };

  const saveSettings = async (nextExpires: number | null, nextDownload: boolean) => {
    setBusy(true);
    try {
      const res = await updateAlbumLink(albumId, {
        expires_at_ms: nextExpires,
        allow_download: nextDownload,
      });
      setExpiresAt(res.expires_at_ms ?? null);
      setAllowDownload(Boolean(res.allow_download));
    } catch (err) {
      notifyError(err, 'Could not update the link');
    } finally {
      setBusy(false);
    }
  };

  const [copied, flashCopied] = useDoneFlash();

  const copy = async () => {
    if (!url) return;
    // Works over plain http too, where the browser has no clipboard API.
    if (await copyToClipboard(url)) {
      flashCopied();
      notifySuccess('Link copied');
    } else {
      notifyError(new Error('Select the link and copy it by hand.'), 'Could not copy the link');
    }
  };

  return (
    <div className="share-link-box">
      <strong style={{ fontSize: 13 }}>Share by link</strong>
      <div className="view-subtitle" style={{ marginTop: 0 }}>
        Anyone on your network with the link can view this album&apos;s photos. They can&apos;t
        change anything or see the rest of your library.
      </div>
      {loading ? null : token && !url ? (
        <div className="error-banner" role="alert">
          This computer&apos;s network address couldn&apos;t be found, so the link can&apos;t be
          built. Check that this computer is connected to your network, then reopen this dialog.
        </div>
      ) : url ? (
        <>
          <div className="share-link-row">
            <input
              className="text-input"
              readOnly
              value={url}
              aria-label="Album link"
              onFocus={(e) => e.currentTarget.select()}
            />
            <button type="button" className="button" onClick={() => void copy()}>
              {copied ? <Check size={13} className="is-done" /> : <Copy size={13} />}
              <span>{copied ? 'Copied' : 'Copy'}</span>
            </button>
          </div>
          {bases.length > 1 && (
            <div className="row" style={{ gap: 6, fontSize: 12 }}>
              <span className="workspace-label">Network address</span>
              <Dropdown
                label="Network address for the link"
                value={base}
                options={bases.map((b) => [b, b.replace(/^https?:\/\//, '')] as const)}
                onChange={setChosenBase}
              />
            </div>
          )}
          {expiresAt !== null && expiresAt <= Date.now() && (
            <div className="error-banner" role="status">
              This link has expired, so it no longer opens. Pick a new time below to turn it back
              on.
            </div>
          )}
          <div className="row" style={{ gap: 12, flexWrap: 'wrap', fontSize: 12 }}>
            <div className="row" style={{ gap: 6 }}>
              <span className="workspace-label">Link works</span>
              <Dropdown
                label="Link expiry"
                disabled={busy}
                value={expiresAt === null ? 'never' : 'custom'}
                options={[
                  ['never', 'until you stop it'],
                  ...(expiresAt !== null
                    ? [
                        [
                          'custom',
                          `${expiresAt <= Date.now() ? 'expired on ' : 'until '}${new Date(
                            expiresAt,
                          ).toLocaleDateString(undefined, {
                            dateStyle: 'medium',
                          })}`,
                        ] as const,
                      ]
                    : []),
                  ['1', 'for 1 day'],
                  ['7', 'for 7 days'],
                  ['30', 'for 30 days'],
                ]}
                onChange={(choice) => {
                  if (choice === 'custom') return;
                  const next =
                    choice === 'never' ? null : Date.now() + Number(choice) * 24 * 60 * 60 * 1000;
                  void saveSettings(next, allowDownload);
                }}
              />
            </div>
            <label className="row" style={{ gap: 6, cursor: 'pointer' }}>
              <input
                type="checkbox"
                aria-label="Allow downloads"
                checked={allowDownload}
                disabled={busy}
                onChange={(e) => void saveSettings(expiresAt, e.target.checked)}
              />
              <span>Allow downloading originals</span>
            </label>
          </div>
          <img
            src={systemQrUrl(url)}
            alt="QR code for the album link"
            width={140}
            height={140}
            style={{ borderRadius: 6, alignSelf: 'flex-start' }}
          />
          <button
            type="button"
            className="button button-danger-quiet"
            style={{ alignSelf: 'flex-start' }}
            disabled={busy}
            onClick={() => void stop()}
          >
            <Link2Off size={13} />
            <span>Stop sharing link</span>
          </button>
        </>
      ) : (
        <button
          type="button"
          className="button"
          style={{ alignSelf: 'flex-start' }}
          disabled={busy}
          onClick={() => void create()}
        >
          <Link2 size={13} />
          <span>{busy ? 'Creating…' : 'Create link'}</span>
        </button>
      )}
    </div>
  );
};
