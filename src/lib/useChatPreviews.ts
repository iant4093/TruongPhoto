import { useEffect, useState } from 'react';
import { useAppStore } from '../store/useAppStore';
import type { AssetSummary, ChatMessageView, SearchHit } from '../types/api';
import { getThumbnailVersions } from './api';
import { withDeadline } from './connection';
import { observeVisibility, pageHidden } from './pageVisibility';

// Saved results can outlive the chat page. Remember updates for exactly
// as long as their original result objects are retained by the store.
// false = no longer available; undefined = no ready thumbnail yet.
type Check = { revision: number; version: number | undefined | false };
const checks = new WeakMap<AssetSummary, Check>();

function currentResults(hits: SearchHit[]): SearchHit[] {
  if (!hits.some(({ asset }) => checks.has(asset) && checks.get(asset)?.version !== asset.thumb_v))
    return hits;
  return hits.flatMap((hit) => {
    const check = checks.get(hit.asset);
    if (!check || check.version === hit.asset.thumb_v) return [hit];
    if (check.version === false) return [];
    return [{ ...hit, asset: { ...hit.asset, thumb_v: check.version } }];
  });
}

/** Library notifications are coalesced by the store. Check the photos
 * already in the conversation, without fetching earlier replies, moving
 * the scroll position or disturbing a pending reply or pagination. */
export function useChatPreviews(
  messages: ChatMessageView[],
  expanded?: { hits: SearchHit[] } | null,
  open = true,
) {
  const revision = useAppStore((s) => s.mediaRefresh);
  const [resolve, setResolve] = useState(() => currentResults);
  useEffect(() => {
    if (!open) return;
    const pending = new Map<string, AssetSummary[]>();
    const remember = ({ asset }: SearchHit) => {
      const previous = checks.get(asset);
      if (!previous) {
        checks.set(asset, { revision, version: asset.thumb_v });
      } else if (previous.revision !== revision) {
        const same = pending.get(asset.id);
        if (same) same.push(asset);
        else pending.set(asset.id, [asset]);
      }
    };
    for (const message of messages) message.hits.forEach(remember);
    expanded?.hits.forEach(remember);
    if (!pending.size) return;

    let request: AbortController | undefined;
    const refresh = async () => {
      request?.abort();
      if (pageHidden() || !pending.size) return;
      const controller = new AbortController();
      request = controller;
      const ids = [...pending.keys()];
      try {
        await withDeadline(
          async (signal) => {
            for (let start = 0; start < ids.length; start += 400) {
              const batch = ids.slice(start, start + 400);
              const result = await getThumbnailVersions(batch, signal);
              if (signal.aborted) return;
              let changed = false;
              for (const id of batch) {
                const version = Object.hasOwn(result, id) ? (result[id] ?? undefined) : false;
                for (const asset of pending.get(id) ?? []) {
                  if (checks.get(asset)?.version !== version) changed = true;
                  checks.set(asset, { revision, version });
                }
                pending.delete(id);
              }
              if (changed) setResolve(() => (hits: SearchHit[]) => currentResults(hits));
            }
          },
          15_000,
          'Checking chat photos timed out.',
          controller,
        );
      } catch {
        // Keep the last good preview. Retry outstanding IDs on return,
        // reconnect or the next library change.
      }
    };
    const stop = observeVisibility(() => void refresh());
    void refresh();
    return () => {
      stop();
      request?.abort();
    };
  }, [messages, expanded, revision, open]);
  return resolve;
}
