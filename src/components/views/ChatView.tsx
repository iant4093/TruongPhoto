import { personFilterChips } from '../../lib/chatPeople';
import { profileGeneration } from '../../lib/profileCache';
import { observeVisibility, pageHidden } from '../../lib/pageVisibility';
import { prefersReducedMotion } from '../../lib/motion';
import React, { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { useShallow } from 'zustand/react/shallow';
import { cycleDialogTab, dialogTriggerProps, focusDialog } from '../../lib/dialogFocus';
import { ASK_AI_CHOICES, askAiLabel } from '../../lib/aiCatalog';
import {
  ArrowUp,
  Download,
  Eye,
  MessageSquare,
  PanelLeft,
  Play,
  Plus,
  RotateCcw,
  Search,
  Sparkles,
  Square,
  Trash2,
  X,
} from 'lucide-react';
import { useChatPreviews } from '../../lib/useChatPreviews';
import { ResourceControls, useRuntime, runtimeLabel } from '../ResourceControls';
import {
  faceThumbUrl,
  releaseChat,
  skipChatReview,
  getMessageHits,
  resolveChatPlan,
  mediaThumbUrl,
  triggerAssetDownload,
} from '../../lib/api';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';
import { formatLocalDate, plural } from '../../lib/format';
import {
  CHAT_PROMPT_LIMIT,
  MAX_CHAT_DRAFTS,
  clearChatDrafts,
  setChatDraft,
  useChatDrafts,
} from '../../store/chatDrafts';
import { isTauri } from '../../lib/tauri';
import { confirmAction, notifyError, notifySuccess } from '../../store/feedback';
import { currentChatRequest, useAppStore } from '../../store/useAppStore';
import type { AssetKind, ChatTier, RouterPlan, ChatMessageView, SearchHit } from '../../types/api';
import { openContextMenu } from '../PhotoMenu';
import { WindowsCaptionButtons, isWindowsPlatform } from '../WindowControls';

const nativeMacTitlebar = typeof navigator !== 'undefined' && /Mac/.test(navigator.platform);
const windowsCaption = !nativeMacTitlebar && isWindowsPlatform();

const SORT_LABELS: Record<string, string> = {
  best: 'Top picks',
  capture_desc: 'Newest first',
  capture_asc: 'Oldest first',
  focal_asc: 'Widest angle first',
  focal_desc: 'Most zoomed first',
  iso_desc: 'Highest ISO first',
  iso_asc: 'Lowest ISO first',
  aperture_asc: 'Widest aperture first',
  shutter_asc: 'Fastest shutter first',
  shutter_desc: 'Longest exposure first',
  duration_desc: 'Longest video first',
};

const chatTierChoice = (tier: ChatTier) => ASK_AI_CHOICES.find((c) => c.tier === tier);

const KIND_LABELS: Record<AssetKind, string> = {
  photo: 'Photo',
  video: 'Video',
  live_photo: 'Live Photo',
  motion_photo: 'Motion Photo',
  raw_jpg_stack: 'RAW + JPG',
};

// Keep the first action stable while the compact runtime status arrives.
// It also works on a new installation before image analysis has run.
const NEWEST_PHOTOS = {
  title: 'Newest photos',
  subtitle: 'Browse by capture date',
  prompt: 'Show my newest still photos',
};

const STARTER_PROMPTS: ReadonlyArray<typeof NEWEST_PHOTOS> = [
  NEWEST_PHOTOS,
  {
    title: 'Explore nature & scenes',
    subtitle: 'Find photos of waterfalls',
    prompt: 'Show me waterfall photos',
  },
  {
    title: 'Camera settings',
    subtitle: 'Show photos taken at ISO 400',
    prompt: 'Show photos at ISO 400',
  },
  {
    title: 'Search text inside photos',
    subtitle: 'Find “OPEN” in indexed text',
    prompt: 'Find photos with the text "OPEN"',
  },
];

const BASIC_PROMPTS: typeof STARTER_PROMPTS = [
  NEWEST_PHOTOS,
  { title: 'My favorites', subtitle: 'Photos and videos you starred', prompt: 'Show my favorites' },
  {
    title: 'Last two weeks',
    subtitle: 'Browse recent library items',
    prompt: 'Show my photos from the last two weeks',
  },
  { title: 'Videos', subtitle: 'Find video clips in your library', prompt: 'Show me videos' },
];

function formatTimestamp(seconds: number): string {
  const totalSec = Math.max(0, Math.floor(seconds));
  const hours = Math.floor(totalSec / 3600);
  const mins = Math.floor((totalSec % 3600) / 60);
  const secs = totalSec % 60;
  if (hours > 0) {
    return `${hours}:${String(mins).padStart(2, '0')}:${String(secs).padStart(2, '0')}`;
  }
  return `${mins}:${String(secs).padStart(2, '0')}`;
}

const threadDate = new Intl.DateTimeFormat(undefined, { month: 'short', day: 'numeric' });
function formatShortTime(ms: number): string {
  if (!Number.isFinite(ms)) return '';
  const diffSec = Math.max(0, Math.floor((Date.now() - ms) / 1000));
  if (diffSec < 60) return 'Just now';
  if (diffSec < 3600) return `${Math.floor(diffSec / 60)}m ago`;
  if (diffSec < 86400) return `${Math.floor(diffSec / 3600)}h ago`;
  return Math.abs(ms) <= 8.64e15 ? threadDate.format(ms) : '';
}

function buildFilterChips(plan: RouterPlan | null, includeSemantic = false): string[] {
  if (!plan || plan.intent === 'answer') return [];
  const chips: string[] = [];

  if (includeSemantic && plan.semantic_query?.trim()) {
    chips.push(`Search: ${plan.semantic_query.trim()}`);
  }
  if (plan.kind) {
    chips.push(`Kind: ${KIND_LABELS[plan.kind] ?? plan.kind}`);
  }
  if (plan.exclude_kind) {
    chips.push(`Exclude: ${KIND_LABELS[plan.exclude_kind] ?? plan.exclude_kind}`);
  }
  if (plan.location_query) {
    chips.push(`Location: ${plan.location_query}`);
  }
  if (plan.exclude_location_query) {
    chips.push(`Not in: ${plan.exclude_location_query}`);
  }
  chips.push(...personFilterChips(plan));
  if (plan.camera_model) {
    chips.push(`Camera: ${plan.camera_model}`);
  }
  if (plan.lens_model) {
    chips.push(`Lens: ${plan.lens_model}`);
  }
  if (plan.focal_length_min_mm != null || plan.focal_length_max_mm != null) {
    const fMin = plan.focal_length_min_mm;
    const fMax = plan.focal_length_max_mm;
    const fmtMm = (v: number) => `${Number.isInteger(v) ? v : Number(v.toFixed(1))}mm`;
    if (fMin != null && fMax != null && Math.abs(fMin - fMax) < 0.05) {
      chips.push(`Focal: ${fmtMm(fMin)}`);
    } else if (fMin != null && fMax != null) {
      chips.push(`Focal: ${fmtMm(fMin)}–${fmtMm(fMax)}`);
    } else if (fMin != null) {
      chips.push(`Focal: ≥ ${fmtMm(fMin)}`);
    } else if (fMax != null) {
      chips.push(`Focal: ≤ ${fmtMm(fMax)}`);
    }
  }
  if (plan.aperture_min_f != null || plan.aperture_max_f != null) {
    const aMin = plan.aperture_min_f;
    const aMax = plan.aperture_max_f;
    const fmtF = (v: number) => `f/${Number(v.toFixed(1))}`;
    if (aMin != null && aMax != null && Math.abs(aMin - aMax) < 0.05) {
      chips.push(`Aperture: ${fmtF(aMin)}`);
    } else if (aMin != null && aMax != null) {
      chips.push(`Aperture: ${fmtF(aMin)}–${fmtF(aMax)}`);
    } else if (aMin != null) {
      chips.push(`Aperture: ≥ ${fmtF(aMin)}`);
    } else if (aMax != null) {
      chips.push(`Aperture: ≤ ${fmtF(aMax)}`);
    }
  }
  if (plan.iso_min != null || plan.iso_max != null) {
    const iMin = plan.iso_min;
    const iMax = plan.iso_max;
    if (iMin != null && iMax != null && iMin === iMax) {
      chips.push(`ISO: ${iMin}`);
    } else if (iMin != null && iMax != null) {
      chips.push(`ISO: ${iMin}–${iMax}`);
    } else if (iMin != null) {
      chips.push(`ISO: ≥ ${iMin}`);
    } else if (iMax != null) {
      chips.push(`ISO: ≤ ${iMax}`);
    }
  }
  if (plan.shutter_speed_min_sec != null || plan.shutter_speed_max_sec != null) {
    const sMin = plan.shutter_speed_min_sec;
    const sMax = plan.shutter_speed_max_sec;
    const fmtShutter = (sec: number) => {
      if (sec >= 1) return `${Number(sec.toFixed(1))}s`;
      return `1/${Math.max(1, Math.round(1 / sec))}s`;
    };
    if (sMin != null && sMax != null && Math.abs(sMin - sMax) / Math.max(sMin, 1e-6) < 0.05) {
      chips.push(`Shutter: ${fmtShutter(sMin)}`);
    } else if (sMin != null && sMax != null) {
      chips.push(`Shutter: ${fmtShutter(sMin)}–${fmtShutter(sMax)}`);
    } else if (sMax != null) {
      chips.push(`Shutter: ≤ ${fmtShutter(sMax)}`);
    } else if (sMin != null) {
      chips.push(`Shutter: ≥ ${fmtShutter(sMin)}`);
    }
  }
  if (plan.orientation) {
    const o = plan.orientation.trim();
    if (o) {
      chips.push(`Orientation: ${o.charAt(0).toUpperCase()}${o.slice(1)}`);
    }
  }
  if (plan.has_people === false) {
    chips.push('People: None');
  } else if (plan.has_people === true) {
    chips.push('People: Present');
  }
  if (plan.min_faces != null || plan.max_faces != null) {
    if (plan.max_faces === 1 && (plan.min_faces == null || plan.min_faces === 1)) {
      chips.push('Faces: Solo');
    } else if (
      plan.min_faces != null &&
      plan.max_faces != null &&
      plan.min_faces === plan.max_faces
    ) {
      chips.push(`Faces: ${plan.min_faces}`);
    } else if (plan.min_faces != null && plan.max_faces != null) {
      chips.push(`Faces: ${plan.min_faces}–${plan.max_faces}`);
    } else if (plan.min_faces != null) {
      chips.push(`Faces: ${plan.min_faces}+`);
    } else if (plan.max_faces != null) {
      chips.push(`Faces: ≤ ${plan.max_faces}`);
    }
  }
  if (plan.sort_by && SORT_LABELS[plan.sort_by]) {
    chips.push(`Sort: ${SORT_LABELS[plan.sort_by]}`);
  }
  for (const tag of plan.tags ?? []) {
    if (tag.trim()) {
      chips.push(`Tag: ${tag.trim()}`);
    }
  }
  if (plan.ocr_terms) {
    chips.push(`OCR: ${plan.ocr_terms}`);
  }
  if (plan.favorite === true) {
    chips.push('Favorites');
  } else if (plan.favorite === false) {
    chips.push('Exclude Favorites');
  }
  if (plan.date_from_ms != null || plan.date_to_ms != null) {
    const from = plan.date_from_ms != null ? formatLocalDate(plan.date_from_ms) : null;
    const to = plan.date_to_ms != null ? formatLocalDate(plan.date_to_ms) : null;
    if (from && to) {
      chips.push(`Date: ${from} → ${to}`);
    } else if (from) {
      chips.push(`From ${from}`);
    } else if (to) {
      chips.push(`Until ${to}`);
    }
  }

  return chips;
}

function renderInlineFormatting(text: string): React.ReactNode[] {
  // Safe inline renderer for **bold** and `code` tokens without dangerouslySetInnerHTML.
  const parts = text.split(/(\*\*[^*]+\*\*|`[^`]+`)/g);
  return parts.map((part, idx) => {
    if (part.startsWith('**') && part.endsWith('**') && part.length > 4) {
      return <strong key={idx}>{part.slice(2, -2)}</strong>;
    }
    if (part.startsWith('`') && part.endsWith('`') && part.length > 2) {
      return (
        <code key={idx} className="chat-inline-code">
          {part.slice(1, -1)}
        </code>
      );
    }
    return <React.Fragment key={idx}>{part}</React.Fragment>;
  });
}

function renderFormattedReply(content: string): React.ReactNode {
  const lines = content.split('\n');
  if (lines.length === 1 && !content.includes('**') && !content.includes('`')) {
    return content;
  }
  return lines.map((line, i) => {
    const bulletMatch = line.match(/^\s*[-*•]\s+(.*)$/);
    if (bulletMatch) {
      return (
        <div key={i} className="chat-reply-bullet">
          <span aria-hidden="true">•</span>
          <span>{renderInlineFormatting(bulletMatch[1])}</span>
        </div>
      );
    }
    return (
      <React.Fragment key={i}>
        {i > 0 && <br />}
        {renderInlineFormatting(line)}
      </React.Fragment>
    );
  });
}

const ThinkingIndicator: React.FC<{
  activeTier: ChatTier;
  startedAt: number | null;
  reviewId?: string;
}> = ({ activeTier, startedAt, reviewId }) => {
  const [skipping, setSkipping] = useState(false);
  const showResults = async () => {
    if (skipping || !reviewId || reviewId !== currentChatRequest()) return;
    setSkipping(true);
    try {
      await skipChatReview(reviewId);
    } catch {
      if (reviewId === currentChatRequest()) {
        setSkipping(false);
        notifyError('Could not skip the photo check. Try again or wait for it to finish.');
      }
    }
  };
  const [thinkingSecs, setThinkingSecs] = useState(() =>
    startedAt ? Math.max(0, Math.floor((Date.now() - startedAt) / 1000)) : 0,
  );

  useEffect(() => {
    const base = startedAt ?? Date.now();
    setThinkingSecs(Math.max(0, Math.floor((Date.now() - base) / 1000)));
    const id = window.setInterval(() => {
      setThinkingSecs(Math.max(0, Math.floor((Date.now() - base) / 1000)));
    }, 500);
    return () => window.clearInterval(id);
  }, [startedAt]);

  const thinkingLabel = skipping
    ? 'Opening results…'
    : reviewId
      ? 'Checking photos…'
      : activeTier === 'tier0'
        ? 'Searching library…'
        : thinkingSecs >= 5
          ? 'Searching the library…'
          : 'Processing request…';

  return (
    <div className="chat-bubble-row is-assistant">
      <div className="chat-assistant-avatar is-pulsing" aria-hidden="true">
        <Sparkles size={13} />
      </div>
      <div className="chat-bubble is-assistant is-thinking">
        <div className="chat-thinking-line">
          <span className="chat-thinking-dots" aria-hidden="true">
            <span />
            <span />
            <span />
          </span>
          <span className="chat-thinking-label" role="status" aria-label="Reply progress">
            {thinkingLabel}
          </span>
          <span
            aria-hidden="true"
            className="chat-elapsed-pill"
            style={{
              fontVariantNumeric: 'tabular-nums',
              minWidth: 28,
              textAlign: 'center',
              opacity: thinkingSecs > 0 ? 1 : 0,
              transition: 'opacity 140ms ease',
            }}
          >
            {thinkingSecs > 0 ? `${thinkingSecs}s` : '0s'}
          </span>
        </div>
        {reviewId && (
          <button
            type="button"
            className="button chat-review-skip"
            disabled={skipping}
            onClick={() => void showResults()}
          >
            Show results now
          </button>
        )}
      </div>
    </div>
  );
};

// A photo grid can be several times taller than the offscreen estimate.
// Measure just the incoming page before scrolling to the latest reply or
// restoring the old row. Other messages can stay offscreen while typing.
function measureChatPage(scroller: HTMLElement, count: number) {
  if (!count || !('contentVisibility' in document.documentElement.style)) return;
  const rows: HTMLElement[] = [];
  let item = scroller.querySelector('.chat-thread-messages > .chat-bubble-row');
  while (
    item instanceof HTMLElement &&
    rows.length < count &&
    item.classList.contains('chat-bubble-row')
  ) {
    rows.push(item);
    item.style.contentVisibility = 'visible';
    item = item.nextElementSibling;
  }
  // Read together so the whole page needs just one measurement pass.
  const heights = rows.map((row) => row.getBoundingClientRect().height);
  rows.forEach((row, i) => {
    if (heights[i] > 0) row.style.containIntrinsicHeight = `auto ${heights[i]}px`;
    row.style.removeProperty('content-visibility');
  });
}

export const ChatView: React.FC = () => {
  const chatSessions = useAppStore((s) => s.chatSessions);
  const activeChatSessionId = useAppStore((s) => s.activeChatSessionId);
  const chatMessages = useAppStore((s) => s.chatMessages);
  const chatActiveFilters = useAppStore((s) => s.chatActiveFilters);
  const chatError = useAppStore((s) => s.chatError);
  const chatChoice = useAppStore((s) => s.chatChoice);
  const chatFailedPrompt = useAppStore((s) => s.chatFailedPrompt);
  const user = useAppStore((s) => s.user);
  const chatSending = useAppStore((s) => s.chatSending);
  const chatPendingStartedAt = useAppStore((s) => s.chatPendingStartedAt);
  const aiDashboard = useAppStore((s) => s.aiDashboard);

  const loadChatSessions = useAppStore((s) => s.loadChatSessions);
  const olderSessionsBefore = useAppStore((s) => s.olderSessionsBefore);
  const [pagingSessions, setPagingSessions] = useState(false);
  const openingId = useAppStore((s) => s.chatOpeningId);
  const [deleting, setDeleting] = useState(false);
  const busy = chatSending || deleting;
  const composerDisabled = busy || !!openingId;
  const selectChatSession = useAppStore((s) => s.selectChatSession);
  const removeChatSession = useAppStore((s) => s.removeChatSession);
  const sendChatPrompt = useAppStore((s) => s.sendChatPrompt);
  const abortChatPrompt = useAppStore((s) => s.abortChatPrompt);
  const clearChatError = useAppStore((s) => s.clearChatError);
  const loadOlderMessages = useAppStore((s) => s.loadOlderMessages);
  const hasOlder = useAppStore((s) => s.chatHasOlder);
  const [paging, setPaging] = useState(false);
  const [expandedHits, setExpandedHits] = useState<{ id: string; hits: SearchHit[] } | null>(null);
  const [loadingHits, setLoadingHits] = useState<string | null>(null);
  const hitRequest = useRef<AbortController | null>(null);
  const openLightbox = useAppStore((s) => s.openLightbox);
  const cancelHits = React.useCallback(() => {
    hitRequest.current?.abort();
    hitRequest.current = null;
    setLoadingHits(null);
  }, []);
  const fetchHits = React.useCallback(
    async (msg: ChatMessageView, show: (hits: SearchHit[]) => void) => {
      cancelHits();
      const request = new AbortController();
      hitRequest.current = request;
      setLoadingHits(msg.id);
      try {
        const hits = await getMessageHits(msg.session_id, msg.id, request.signal);
        if (!request.signal.aborted) show(hits);
      } catch (err) {
        if (!request.signal.aborted) notifyError(err, 'Could not load all results');
      } finally {
        if (hitRequest.current === request) {
          setLoadingHits(null);
          hitRequest.current = null;
        }
      }
    },
    [cancelHits],
  );
  const toggleHits = React.useCallback(
    (msg: ChatMessageView) => {
      setExpandedHits(null);
      if (expandedHits?.id === msg.id || !msg.has_more_hits) {
        cancelHits();
        if (expandedHits?.id !== msg.id) setExpandedHits({ id: msg.id, hits: msg.hits });
        return;
      }
      void fetchHits(msg, (hits) => setExpandedHits({ id: msg.id, hits }));
    },
    [cancelHits, expandedHits, fetchHits],
  );
  const setActiveNav = useAppStore((s) => s.setActiveNav);
  const runSearch = useAppStore((s) => s.runSearch);

  const drafts = useChatDrafts((s) => s.drafts);
  const promptInput = chatSending ? '' : (drafts.get(activeChatSessionId) ?? '');
  const draftLimit = drafts.size >= MAX_CHAT_DRAFTS && !drafts.has(activeChatSessionId);
  const promptTooLong =
    promptInput.length > CHAT_PROMPT_LIMIT &&
    Array.from(promptInput.trim()).length > CHAT_PROMPT_LIMIT;
  const [threadsOpen, setThreadsOpen] = useState(() =>
    typeof window !== 'undefined' ? window.innerWidth > 960 : true,
  );
  const [isNarrowViewport, setIsNarrowViewport] = useState(() =>
    typeof window !== 'undefined' ? window.innerWidth <= 960 : false,
  );
  const [resourceError, setResourceError] = useState('');
  const actionBar = useRef<HTMLDivElement>(null);
  const runtime = useRuntime(chatSending, false, currentChatRequest);

  const reviewId =
    chatSending && runtime?.reviewId === currentChatRequest() ? runtime?.reviewId : undefined;

  const textareaRef = useRef<HTMLTextAreaElement>(null);
  const scrollContainerRef = useRef<HTMLDivElement>(null);
  const lastAssistantRef = useRef<HTMLDivElement>(null);
  const messagesEndRef = useRef<HTMLDivElement>(null);
  const stickToBottomRef = useRef(true);
  const sessionEpochRef = useRef(0);
  const pendingPage = useRef<{
    before: ChatMessageView[];
    anchor: Element | null;
    top: number;
  } | null>(null);
  const lastScrollSession = useRef<string | null | undefined>(undefined);

  const focusComposerIfFinePointer = () => {
    if (
      typeof window !== 'undefined' &&
      typeof window.matchMedia === 'function' &&
      window.matchMedia('(pointer: coarse)').matches
    ) {
      return;
    }
    textareaRef.current?.focus({ preventScroll: true });
  };

  useEffect(() => {
    if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return;
    const mq = window.matchMedia('(max-width: 960px)');
    const onChange = (e: MediaQueryListEvent) => {
      setIsNarrowViewport(e.matches);
      if (e.matches) setThreadsOpen(false);
    };
    setIsNarrowViewport(mq.matches);
    mq.addEventListener('change', onChange);
    return () => mq.removeEventListener('change', onChange);
  }, []);

  const drawerRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!threadsOpen || !isNarrowViewport) return;
    const restoreFocus = focusDialog(drawerRef.current, '.chat-threads-close-mobile');
    const layer = pushEscapeLayer();
    const onKeyDown = (event: KeyboardEvent) => {
      if (!isTopEscapeLayer(layer)) return;
      cycleDialogTab(event, drawerRef.current);
      if (event.key === 'Escape') {
        event.preventDefault();
        event.stopPropagation();
        setThreadsOpen(false);
      }
    };
    document.addEventListener('keydown', onKeyDown);
    return () => {
      document.removeEventListener('keydown', onKeyDown);
      popEscapeLayer(layer);
      restoreFocus();
    };
  }, [isNarrowViewport, threadsOpen]);

  const basicOnly = !!(runtime?.mode === 'gaming' || runtime?.pressure || runtime?.memory_limited);
  const resolvedTier: ChatTier | null = basicOnly
    ? 'tier0'
    : (runtime?.active_chat_tier ?? aiDashboard?.state.active_chat_tier ?? null);
  const activeTier: ChatTier = resolvedTier ?? 'tier0';
  const basicStarters = activeTier === 'tier0' || runtime?.phase === 'fallback';
  const tierLabel = resolvedTier ? `Ask AI · ${askAiLabel(resolvedTier)}` : null;
  const tierTooltip = resolvedTier ? chatTierChoice(resolvedTier)?.summary : undefined;
  const activeSession = React.useMemo(
    () => chatSessions.find((s) => s.id === activeChatSessionId),
    [chatSessions, activeChatSessionId],
  );
  const activeFilterBarChips = React.useMemo(
    () => buildFilterChips(chatActiveFilters, true),
    [chatActiveFilters],
  );

  // Don't read saved conversations behind a closed phone drawer. Once
  // fetched, reuse the list on repeated opens until the view is retired.
  const needsList = useRef(true);
  const listAttempt = useRef(0);
  const [listStatus, setListStatus] = useState<'loading' | 'ready' | 'failed'>('loading');
  const invalidateList = React.useCallback(() => {
    needsList.current = true;
    listAttempt.current++;
  }, []);
  const refreshList = React.useCallback(() => {
    if (!needsList.current || pageHidden()) return;
    needsList.current = false;
    const attempt = ++listAttempt.current;
    setListStatus('loading');
    void loadChatSessions().then(
      () => {
        if (listAttempt.current === attempt) setListStatus('ready');
      },
      () => {
        if (listAttempt.current !== attempt) return;
        needsList.current = true;
        setListStatus('failed');
      },
    );
  }, [loadChatSessions]);

  useEffect(() => {
    if (!threadsOpen) return;
    refreshList();
    const stop = observeVisibility(refreshList);
    window.addEventListener('online', refreshList);
    return () => {
      stop();
      window.removeEventListener('online', refreshList);
    };
  }, [threadsOpen, refreshList]);

  useEffect(() => {
    const profile = profileGeneration();
    let trimTimer: ReturnType<typeof setTimeout> | undefined;
    const onVisibility = () => {
      clearTimeout(trimTimer);
      if (!pageHidden()) return;
      void releaseChat().catch(() => {});
      // Keep the current scroll position through brief app switches.
      trimTimer = setTimeout(() => {
        if (!pageHidden()) return;
        invalidateList();
        hitRequest.current?.abort();
        setExpandedHits(null);
        setLoadingHits(null);
        useAppStore.getState().releaseChatHistory();
      }, 30_000);
    };
    const stopObserving = observeVisibility(onVisibility);
    return () => {
      clearTimeout(trimTimer);
      stopObserving();
      invalidateList();
      if (profile !== profileGeneration()) return;
      useAppStore.getState().releaseChatHistory();
      void releaseChat().catch(() => {});
    };
  }, [invalidateList]);

  const showOlder = async () => {
    const el = scrollContainerRef.current;
    if (paging || !el) return;
    const epoch = sessionEpochRef.current;
    const anchor = el.querySelector('.chat-bubble-row');
    const page = { before: chatMessages, anchor, top: anchor?.getBoundingClientRect().top ?? 0 };
    pendingPage.current = page;
    setPaging(true);
    try {
      await loadOlderMessages();
    } catch (err) {
      if (epoch === sessionEpochRef.current) notifyError(err, 'Could not load earlier messages');
    } finally {
      if (pendingPage.current === page && useAppStore.getState().chatMessages === page.before)
        pendingPage.current = null;
      setPaging(false);
    }
  };

  // A growing draft or an on-screen keyboard can shrink the reading area.
  // Follow only if the reader was at the very end before that resize. The
  // taller threshold for new replies would pull someone reading nearby.
  useLayoutEffect(() => {
    const stream = scrollContainerRef.current;
    if (!stream || typeof ResizeObserver === 'undefined') return;
    let previousHeight = stream.clientHeight;
    const observer = new ResizeObserver(() => {
      const height = stream.clientHeight;
      if (!height || height === previousHeight) return;
      const oldHeight = previousHeight;
      previousHeight = height;
      if (height >= oldHeight || pendingPage.current) return;
      const end = stream.scrollHeight;
      if (end - stream.scrollTop - oldHeight <= 2 && stream.querySelector('.chat-bubble-row')) {
        stream.scrollTop = end;
      }
    });
    observer.observe(stream);
    return () => observer.disconnect();
  }, []);

  // When returning from Timeline the status (and any memory advice) can
  // arrive after the saved messages. Follow it once, never on every poll.
  const runtimeReady = !!runtime;
  useLayoutEffect(() => {
    if (!runtimeReady || !stickToBottomRef.current) return;
    const scroller = scrollContainerRef.current;
    if (scroller?.querySelector('.chat-bubble-row')) scroller.scrollTop = scroller.scrollHeight;
  }, [runtimeReady]);

  // The review action can appear long after the first thinking bubble.
  // Keep it visible at the end without pulling a reader away from history.
  useLayoutEffect(() => {
    const scroller = scrollContainerRef.current;
    if (reviewId && scroller && stickToBottomRef.current)
      scroller.scrollTop = scroller.scrollHeight;
  }, [reviewId]);

  // Smooth auto-scroll: follow thinking bubble to bottom, and frame new photo-heavy replies at their header.
  useLayoutEffect(() => {
    // A new conversation starts with the resource status in view. Only scroll
    // to the bottom when opening a conversation that already has messages.
    if (
      lastScrollSession.current !== activeChatSessionId ||
      (!chatSending && !chatMessages.length)
    ) {
      lastScrollSession.current = activeChatSessionId;
      pendingPage.current = null;
      stickToBottomRef.current = true;
      const scroller = scrollContainerRef.current;
      if (scroller) {
        measureChatPage(scroller, chatMessages.length + Number(chatSending));
        scroller.scrollTop = chatMessages.length || chatSending ? scroller.scrollHeight : 0;
      }
      return;
    }
    const page = pendingPage.current;
    if (page) {
      pendingPage.current = null;
      const added = chatMessages.length - page.before.length;
      if (added > 0 && chatMessages[added]?.id === page.before[0]?.id) {
        // Chromium may have already anchored the reader. Correct only the remaining
        // distance before paint, even if they scrolled while waiting for the page.
        const el = scrollContainerRef.current;
        if (el && page.anchor?.isConnected) {
          measureChatPage(el, added);
          const delta = page.anchor.getBoundingClientRect().top - page.top;
          if (Math.abs(delta) > 0.5) el.scrollTop += delta;
        }
        return;
      }
    }
    if (!stickToBottomRef.current && !chatSending) return;
    const behavior = pageHidden() || prefersReducedMotion() ? 'auto' : 'smooth';
    if (chatSending) {
      messagesEndRef.current?.scrollIntoView?.({ behavior, block: 'end' });
      return;
    }
    const lastMsg = chatMessages[chatMessages.length - 1];
    if (lastMsg?.role === 'assistant' && lastMsg.hits.length > 0 && lastAssistantRef.current) {
      lastAssistantRef.current.scrollIntoView?.({ behavior, block: 'start' });
    } else {
      messagesEndRef.current?.scrollIntoView?.({ behavior, block: 'end' });
    }
  }, [activeChatSessionId, chatMessages, chatSending]);

  const handleOpenInSearch = React.useCallback(
    async (plan: RouterPlan | null) => {
      if (!plan) return;
      try {
        await runSearch(await resolveChatPlan(plan));
      } catch (err) {
        notifyError(err, 'Could not open search results');
      }
    },
    [runSearch],
  );

  // Native sizing avoids forcing layout on every keystroke. Keep the
  // pre-paint fallback for webviews that still need an explicit height.
  useLayoutEffect(() => {
    const el = textareaRef.current;
    if (!el || globalThis.CSS?.supports?.('field-sizing', 'content')) return;
    el.style.height = 'auto';
    el.style.height = `${Math.min(180, Math.max(44, el.scrollHeight))}px`;
  }, [promptInput]);

  useEffect(() => {
    sessionEpochRef.current += 1;
    setExpandedHits(null);
    setLoadingHits(null);
    focusComposerIfFinePointer();
    return () => {
      hitRequest.current?.abort();
      hitRequest.current = null;
    };
  }, [activeChatSessionId]);

  const submitPrompt = React.useCallback(
    async (text: string, choices?: Record<string, string>) => {
      const trimmed = text.trim();
      if (!trimmed || composerDisabled || Array.from(trimmed).length > CHAT_PROMPT_LIMIT) return;
      const epoch = sessionEpochRef.current;
      try {
        if (choices) await sendChatPrompt(trimmed, undefined, choices);
        else await sendChatPrompt(trimmed);
      } catch {
        // The failure shows inline. Drafts are only cleared on a successful reply.
      } finally {
        if (epoch === sessionEpochRef.current) {
          focusComposerIfFinePointer();
        }
      }
    },
    [composerDisabled, sendChatPrompt],
  );

  const currentResults = useChatPreviews(chatMessages, expandedHits);
  // Keep the photo grids and formatted replies stable across keystrokes and
  // status polls. The composer has its own, much cheaper render path.
  const messageRows = React.useMemo(
    () =>
      chatMessages.map((msg, msgIndex) => {
        const stableKey = (msg as { _clientKey?: string })._clientKey ?? msg.id;
        if (msg.role === 'user') {
          return (
            <div key={stableKey} className="chat-bubble-row is-user">
              <div className="chat-bubble is-user">{msg.content}</div>
            </div>
          );
        }

        const filterChips = buildFilterChips(msg.plan);
        const expanded = expandedHits?.id === msg.id;
        const hits = currentResults(expanded ? expandedHits.hits : msg.hits);
        const openHit = (hit: SearchHit) => {
          const show = (items: SearchHit[], remaining: string[] = []) => {
            const ids = new Set(items.map((item) => item.asset.id));
            for (const id of remaining) ids.add(id);
            if (!ids.has(hit.asset.id)) {
              notifyError(new Error('The item is no longer available.'), 'Cannot open this result');
              return;
            }
            openLightbox(hit.asset.id, Array.from(ids), hit.timestamp_sec ?? null);
          };
          // Saved conversations omit the tail of the result list. Only
          // resolve it when opening the viewer, using the current library
          // scope. Do not keep those extra thumbnails in conversation state.
          if (!expanded && msg.has_more_hits && !msg.remaining_hit_ids?.length) {
            void fetchHits(msg, show);
          } else {
            cancelHits();
            show(hits, expanded ? undefined : msg.remaining_hit_ids);
          }
        };
        const suggestions = msg.plan?.follow_up_suggestions ?? [];
        const isLastMessage = msgIndex === chatMessages.length - 1;

        return (
          <div
            key={msg.id}
            ref={isLastMessage ? lastAssistantRef : undefined}
            className="chat-bubble-row is-assistant"
          >
            <div className="chat-assistant-avatar" aria-hidden="true">
              <Sparkles size={13} />
            </div>
            <div className="chat-bubble is-assistant">
              <div className="row" style={{ gap: 8, marginBottom: 4, flexWrap: 'wrap' }}>
                <span className="chat-assistant-name">TruongPhoto AI</span>
                {msg.elapsed_ms != null && (
                  <span className="chat-elapsed-pill">{(msg.elapsed_ms / 1000).toFixed(1)}s</span>
                )}
                {msg.reranked && (
                  <span className="chat-rerank-badge">
                    <Sparkles size={10} aria-hidden="true" />
                    <span>Photos checked</span>
                  </span>
                )}
              </div>

              <div className="chat-assistant-text">{renderFormattedReply(msg.content)}</div>

              {filterChips.length > 0 && (
                <div className="chat-filter-chips" aria-label="Applied filters">
                  {filterChips.map((chip) =>
                    // Past results describe their own search. Only the current
                    // filter set can be edited by the next message.
                    !isLastMessage || !activeFilterBarChips.includes(chip) ? (
                      <span className="chat-filter-chip" key={chip}>
                        <span>{chip}</span>
                      </span>
                    ) : (
                      <button
                        key={chip}
                        type="button"
                        className="chat-filter-chip is-removable"
                        aria-label={`Remove ${chip}`}
                        title={`Remove ${chip}`}
                        disabled={composerDisabled}
                        onClick={() => void submitPrompt(`Remove the ${chip} filter`)}
                      >
                        <span>{chip}</span>
                        <X size={10} aria-hidden="true" />
                      </button>
                    ),
                  )}
                </div>
              )}

              {(hits.length > 0 || msg.has_more_hits) && (
                <div className="chat-results-block" aria-busy={loadingHits === msg.id}>
                  <div className="chat-results-header">
                    <div className="chat-results-meta">
                      {msg.has_more_hits && !expanded
                        ? 'Matching photos and videos'
                        : `${hits.length} matching ${hits.length === 1 ? 'item' : 'items'}`}
                    </div>
                    {msg.plan && msg.plan.intent !== 'answer' && (
                      <button
                        type="button"
                        className="chat-open-search-btn"
                        onClick={() => void handleOpenInSearch(msg.plan)}
                      >
                        <Search size={11} aria-hidden="true" />
                        <span>Open in Search</span>
                      </button>
                    )}
                  </div>
                  <div className="chat-hit-grid-full">
                    {hits.slice(0, expanded ? undefined : 8).map((hit) => {
                      const title = hit.asset.title || hit.asset.camera_model || 'Media item';
                      const hasTs = hit.timestamp_sec != null && hit.timestamp_sec > 0;
                      return (
                        <button
                          key={`${msg.id}-${hit.asset.id}-${hit.timestamp_sec ?? 'photo'}`}
                          type="button"
                          className="chat-hit-thumb"
                          aria-label={`Open ${title}`}
                          onClick={() => openHit(hit)}
                          onContextMenu={(e) =>
                            openContextMenu(e, [
                              {
                                id: 'chat-hit-open',
                                label: 'Open in Viewer',
                                icon: <Eye size={14} />,
                                onSelect: () => openHit(hit),
                              },
                              {
                                id: 'chat-hit-download',
                                label: 'Download Original',
                                icon: <Download size={14} />,
                                onSelect: () => {
                                  triggerAssetDownload(hit.asset.id);
                                },
                              },
                            ])
                          }
                        >
                          <img
                            src={mediaThumbUrl(hit.asset.id, hit.asset.thumb_v)}
                            alt={title}
                            loading="lazy"
                            decoding="async"
                          />
                          {hasTs && (
                            <span className="search-ts-badge">
                              <Play size={9} fill="currentColor" />
                              <span>{formatTimestamp(hit.timestamp_sec!)}</span>
                            </span>
                          )}
                        </button>
                      );
                    })}
                  </div>
                  {(msg.has_more_hits || msg.hits.length > 8) && (
                    <button
                      type="button"
                      className="button button-quiet"
                      aria-expanded={expanded}
                      disabled={loadingHits === msg.id}
                      onClick={() => void toggleHits(msg)}
                    >
                      {expanded
                        ? 'Show fewer'
                        : loadingHits === msg.id
                          ? 'Loading…'
                          : msg.has_more_hits
                            ? 'Show all results'
                            : `Show all ${msg.hits.length} results`}
                    </button>
                  )}
                </div>
              )}

              {suggestions.length > 0 && (
                <div className="chat-suggestions" style={{ padding: 0, marginTop: 4 }}>
                  {suggestions.map((suggestion) => (
                    <button
                      key={suggestion}
                      type="button"
                      className="chat-suggestion-pill"
                      disabled={composerDisabled}
                      onClick={() => void submitPrompt(suggestion)}
                    >
                      {suggestion}
                    </button>
                  ))}
                </div>
              )}
            </div>
          </div>
        );
      }),
    [
      chatMessages,
      currentResults,
      activeFilterBarChips,
      cancelHits,
      composerDisabled,
      expandedHits,
      fetchHits,
      handleOpenInSearch,
      openLightbox,
      submitPrompt,
      loadingHits,
      toggleHits,
    ],
  );

  const handleFormSubmit = (event: React.FormEvent) => {
    event.preventDefault();
    void submitPrompt(promptInput);
  };

  const handleComposerKeyDown = (event: React.KeyboardEvent<HTMLTextAreaElement>) => {
    // Enter that confirms an input-method word (e.g. Vietnamese or Japanese typing) isn't a send.
    if (event.nativeEvent.isComposing || event.keyCode === 229) return;
    if (event.key === 'Enter' && !event.shiftKey) {
      event.preventDefault();
      void submitPrompt(promptInput);
    }
  };

  const handleNewChat = async () => {
    await selectChatSession(null);
    if (isNarrowViewport) setThreadsOpen(false);
    focusComposerIfFinePointer();
  };

  const discardDrafts = async () => {
    const ok = await confirmAction(
      `Discard ${plural(drafts.size, 'draft')}?`,
      'Discard drafts',
      'This clears unsent prompts in all conversations on this device. Sent messages stay in your history.',
    );
    if (ok && useChatDrafts.getState().drafts === drafts) clearChatDrafts();
  };

  const handleDeleteSession = React.useCallback(
    async (sessionId: string) => {
      const title = chatSessions.find((session) => session.id === sessionId)?.title;
      if (
        !(await confirmAction(
          'Delete conversation?',
          'Delete',
          `All messages and any unsent draft in “${title || 'New Conversation'}” will be permanently deleted. Your photos will stay in the library.`,
        ))
      )
        return;
      const current = useAppStore.getState();
      if (current.chatSending || current.chatOpeningId) return;
      setDeleting(true);
      try {
        await removeChatSession(sessionId);
        notifySuccess('Deleted conversation');
      } catch (err) {
        notifyError(err, 'Could not delete conversation');
      } finally {
        setDeleting(false);
      }
    },
    [chatSessions, removeChatSession],
  );

  // Typing only changes a row when a draft is created or removed. Avoid
  // formatting dates and reconciling the saved history for every keypress.
  const draftIds = useChatDrafts(useShallow((s) => Array.from(s.drafts.keys())));
  const threadRows = React.useMemo(() => {
    if (!threadsOpen) return null;
    const open = (id: string) => {
      void selectChatSession(id).catch((err) => notifyError(err, 'Could not load conversation'));
      if (isNarrowViewport) setThreadsOpen(false);
    };
    return chatSessions.map((session) => {
      const isActive = session.id === activeChatSessionId;
      return (
        <div
          key={session.id}
          className={`chat-thread-row${isActive ? ' is-active' : ''}`}
          onContextMenu={(e) =>
            openContextMenu(e, [
              {
                id: 'thread-open',
                label: 'Open Conversation',
                icon: <MessageSquare size={14} />,
                disabled: busy,
                onSelect: () => open(session.id),
              },
              { type: 'separator', id: 'thread-sep' },
              {
                id: 'thread-del',
                label: 'Delete Conversation',
                icon: <Trash2 size={14} />,
                danger: true,
                disabled: composerDisabled,
                onSelect: () => handleDeleteSession(session.id),
              },
            ])
          }
        >
          <button
            type="button"
            className="chat-thread-btn"
            aria-current={isActive || undefined}
            disabled={busy}
            onClick={() => open(session.id)}
          >
            <span className="chat-thread-title">{session.title}</span>
            <span className="chat-thread-time">
              {draftIds.includes(session.id) && !(isActive && chatSending) ? 'Draft · ' : ''}
              {formatShortTime(session.updated_at_ms)}
            </span>
          </button>
          <button
            type="button"
            className="icon-button chat-thread-delete"
            aria-label={`Delete ${session.title}`}
            title="Delete conversation"
            disabled={composerDisabled}
            onClick={(e) => {
              e.stopPropagation();
              void handleDeleteSession(session.id);
            }}
          >
            <Trash2 size={13} />
          </button>
        </div>
      );
    });
  }, [
    activeChatSessionId,
    busy,
    chatSending,
    chatSessions,
    composerDisabled,
    draftIds,
    handleDeleteSession,
    isNarrowViewport,
    selectChatSession,
    threadsOpen,
  ]);

  return (
    <div className="chat-workspace" aria-label="Ask AI Assistant">
      {threadsOpen && (
        <div
          ref={drawerRef}
          className="chat-threads-rail"
          aria-label="Conversations"
          role={isNarrowViewport ? 'dialog' : 'complementary'}
          aria-modal={isNarrowViewport || undefined}
          tabIndex={-1}
        >
          <div className="chat-threads-header">
            <button
              type="button"
              className="button button-primary chat-new-btn"
              disabled={busy}
              onClick={() => void handleNewChat()}
            >
              <Plus size={14} />
              <span>
                New Chat{drafts.has(null) && activeChatSessionId !== null ? ' · Draft' : ''}
              </span>
            </button>
            <button
              type="button"
              className="icon-button chat-threads-close-mobile"
              aria-label="Hide conversations"
              onClick={() => setThreadsOpen(false)}
            >
              <X size={15} />
            </button>
          </div>

          <div className="chat-threads-list">
            {listStatus === 'failed' && (
              <div className="chat-threads-empty">
                <p role="status">
                  {chatSessions.length
                    ? 'Could not refresh conversations.'
                    : 'Could not load conversations.'}
                </p>
                <button type="button" className="button" onClick={refreshList}>
                  Retry conversations
                </button>
              </div>
            )}
            {chatSessions.length === 0 && listStatus !== 'failed' && (
              <div className="chat-threads-empty" role="status">
                {listStatus === 'loading'
                  ? 'Loading conversations…'
                  : 'No conversations yet. Ask a question to start one.'}
              </div>
            )}
            {threadRows}
            {olderSessionsBefore && listStatus !== 'loading' && (
              <button
                type="button"
                className="button button-quiet"
                disabled={busy || pagingSessions}
                onClick={() => {
                  setPagingSessions(true);
                  void loadChatSessions(true)
                    .catch((err) => notifyError(err, 'Could not load conversations'))
                    .finally(() => setPagingSessions(false));
                }}
              >
                {pagingSessions ? 'Loading…' : 'Earlier conversations'}
              </button>
            )}
          </div>

          <div className="chat-threads-footer">
            {drafts.size > 0 && !chatSending && (
              <button
                type="button"
                className="button button-quiet"
                disabled={composerDisabled}
                onClick={() => void discardDrafts()}
              >
                Discard drafts ({drafts.size})
              </button>
            )}
            <div className="row" style={{ justifyContent: 'space-between', gap: 6 }}>
              <span
                className="row"
                title={tierTooltip}
                style={{ gap: 6, fontSize: 12, color: 'var(--text-secondary)' }}
              >
                <Sparkles size={13} />
                <span>{tierLabel ?? 'Checking status…'}</span>
              </span>
              {user?.role === 'admin' && (
                <button
                  type="button"
                  className="button button-quiet"
                  style={{ minHeight: 24, padding: '2px 7px', fontSize: 11 }}
                  onClick={() => setActiveNav('settings', 'ai')}
                >
                  Models
                </button>
              )}
            </div>
          </div>
        </div>
      )}

      {threadsOpen && isNarrowViewport && (
        <div
          className="chat-threads-scrim"
          aria-hidden="true"
          onClick={() => setThreadsOpen(false)}
        />
      )}

      <div className="chat-main-pane">
        <div className="chat-main-topbar" data-tauri-drag-region="deep">
          <div className="row" style={{ gap: 8, minWidth: 0 }}>
            <button
              type="button"
              className={`icon-button${threadsOpen ? ' is-active' : ''}`}
              aria-label={threadsOpen ? 'Hide conversations' : 'Show conversations'}
              title={threadsOpen ? 'Hide conversations' : 'Show conversations'}
              aria-expanded={threadsOpen}
              {...(isNarrowViewport ? dialogTriggerProps : {})}
              onClick={() => setThreadsOpen((prev) => !prev)}
            >
              <PanelLeft size={16} />
            </button>
            <h1 className="chat-main-title" data-tauri-drag-region>
              {openingId ? (
                <span role="status">Opening conversation…</span>
              ) : (
                activeSession?.title || 'New Conversation'
              )}
            </h1>
            {tierLabel && (
              <span className="badge badge-info" title={tierTooltip}>
                {tierLabel}
              </span>
            )}
          </div>

          <div
            ref={actionBar}
            className="row chat-topbar-actions"
            style={{ gap: 6, marginLeft: 'auto' }}
          >
            {user?.role === 'admin' && (
              <ResourceControls variant="chat" status={runtime} onError={setResourceError} />
            )}
            {(!threadsOpen || isNarrowViewport) && (
              <button
                type="button"
                className="button"
                disabled={busy}
                aria-label="New Chat"
                title="New Chat"
                onClick={() => void handleNewChat()}
              >
                <Plus size={14} />
                <span>
                  New Chat{drafts.has(null) && activeChatSessionId !== null ? ' · Draft' : ''}
                </span>
              </button>
            )}
          </div>
          {isTauri() && windowsCaption && <WindowsCaptionButtons />}
        </div>

        {resourceError && user?.role === 'admin' && (
          <div className="chat-resource-error">
            <span role="alert">{resourceError}</span>
            <button
              type="button"
              className="icon-button"
              aria-label="Dismiss AI warning"
              onClick={() => {
                setResourceError('');
                actionBar.current?.querySelector('button')?.focus({ preventScroll: true });
              }}
            >
              <X size={15} />
            </button>
          </div>
        )}

        <div
          ref={scrollContainerRef}
          className="chat-stream-scroll"
          onScroll={(e) => {
            const el = e.currentTarget;
            const page = pendingPage.current;
            if (page?.anchor && page.before === useAppStore.getState().chatMessages) {
              page.top = page.anchor.getBoundingClientRect().top;
            }
            stickToBottomRef.current = el.scrollHeight - el.scrollTop - el.clientHeight < 96;
          }}
        >
          <div className="chat-stream-inner">
            {runtime !== undefined && (
              <div className="runtime-line" role="status" aria-label="AI resources">
                {runtimeLabel(runtime)}
                {runtime && !runtime.stale && runtime.chat_bytes
                  ? ` · ${(runtime.chat_bytes / 1073741824).toFixed(1)} GiB chat RAM`
                  : ''}
              </div>
            )}
            {user?.role === 'admin' && !chatSending && (
              <ResourceControls variant="hint" status={runtime} />
            )}
            {hasOlder && (
              <button
                className="button"
                disabled={composerDisabled || paging}
                onClick={() => void showOlder()}
              >
                {paging ? 'Loading…' : 'Earlier messages'}
              </button>
            )}
            {chatMessages.length === 0 && !chatSending && !chatError ? (
              <div className="chat-welcome">
                <div className="chat-welcome-icon" aria-hidden="true">
                  <Sparkles size={22} strokeWidth={1.6} />
                </div>
                <h2 className="chat-welcome-title">Ask anything about your photos</h2>
                <p className="chat-welcome-subtitle">
                  {basicStarters
                    ? 'These searches use saved dates, favorites and media types. You can also search text already indexed in your photos.'
                    : runtime?.mode === 'balanced'
                      ? 'Search by person, date, camera or text. Of these examples, only the waterfall search may load the chat model.'
                      : 'Search locally by scene, people, camera, location or text in images. Refine your search as you go.'}
                </p>

                <div className="chat-starter-grid">
                  {(basicStarters ? BASIC_PROMPTS : STARTER_PROMPTS).map((item) => (
                    <button
                      key={item.prompt}
                      type="button"
                      className="chat-starter-card"
                      disabled={composerDisabled}
                      onClick={() => void submitPrompt(item.prompt)}
                    >
                      <span className="chat-starter-title">{item.title}</span>
                      <span className="chat-starter-sub">{item.subtitle}</span>
                    </button>
                  ))}
                </div>
              </div>
            ) : (
              <div className="chat-thread-messages">
                {messageRows}

                {chatSending && (
                  <ThinkingIndicator
                    key={chatPendingStartedAt}
                    activeTier={activeTier}
                    startedAt={chatPendingStartedAt}
                    reviewId={reviewId}
                  />
                )}

                {chatChoice && chatFailedPrompt && !chatSending && (
                  <section className="chat-person-choice" aria-label="Choose a person">
                    <div className="row">
                      <strong role="status">{chatError}</strong>
                      <button
                        className="icon-button"
                        type="button"
                        aria-label="Cancel person selection"
                        onClick={clearChatError}
                      >
                        <X size={16} />
                      </button>
                    </div>
                    <div>
                      {chatChoice.people.map((p, i) => (
                        <button
                          type="button"
                          key={p.id}
                          className="button"
                          disabled={!!promptInput.trim() && promptInput.trim() !== chatFailedPrompt}
                          onClick={() =>
                            void submitPrompt(chatFailedPrompt, {
                              ...chatChoice.selected,
                              [chatChoice.key]: p.id,
                            })
                          }
                        >
                          {p.cover_face_id && (
                            <img
                              width={64}
                              height={64}
                              loading="lazy"
                              alt=""
                              src={faceThumbUrl(p.cover_face_id)}
                            />
                          )}
                          <span>
                            {p.name} · {i + 1}
                          </span>
                          <small>
                            {p.face_count} {p.face_count === 1 ? 'face' : 'faces'}
                          </small>
                        </button>
                      ))}
                    </div>
                    {promptInput.trim() && promptInput.trim() !== chatFailedPrompt && (
                      <small>Send your edited prompt to update the choices.</small>
                    )}
                  </section>
                )}
                {chatError && !chatChoice && !chatSending && (
                  <div className="chat-inline-error" role="alert">
                    <span>{chatError}</span>
                    <div className="row" style={{ gap: 6, flexShrink: 0 }}>
                      {chatFailedPrompt && (
                        <button
                          type="button"
                          className="button"
                          style={{ minHeight: 26, padding: '2px 9px', fontSize: 11 }}
                          onClick={() => {
                            const retryText = chatFailedPrompt;
                            clearChatError();
                            void submitPrompt(retryText);
                          }}
                        >
                          <RotateCcw size={11} />
                          <span>Retry</span>
                        </button>
                      )}
                      <button
                        type="button"
                        className="icon-button"
                        style={{ width: 24, height: 24 }}
                        aria-label="Dismiss error"
                        onClick={clearChatError}
                      >
                        <X size={12} />
                      </button>
                    </div>
                  </div>
                )}
              </div>
            )}
            <div ref={messagesEndRef} />
          </div>
        </div>

        <div className="chat-composer-dock">
          {activeFilterBarChips.length > 0 && (
            <div
              className="chat-active-filters-bar"
              role="group"
              aria-label="Active conversation filters"
            >
              <span className="chat-active-filters-label">Active:</span>
              <div className="chat-filter-chips" style={{ marginTop: 0 }}>
                {activeFilterBarChips.map((chip) => (
                  <button
                    key={chip}
                    type="button"
                    className="chat-filter-chip is-removable"
                    aria-label={`Remove ${chip}`}
                    title={`Remove ${chip}`}
                    disabled={composerDisabled}
                    onClick={() => void submitPrompt(`Remove the ${chip} filter`)}
                  >
                    <span>{chip}</span>
                    <X size={10} aria-hidden="true" />
                  </button>
                ))}
              </div>
              <button
                type="button"
                className="chat-clear-filters-btn"
                disabled={composerDisabled}
                onClick={() => void submitPrompt('Clear filters')}
              >
                Clear filters
              </button>
            </div>
          )}
          {(promptTooLong || draftLimit) && (
            <div role="alert" className="view-subtitle" id="chat-input-warning">
              {draftLimit
                ? `You have ${MAX_CHAT_DRAFTS} drafts. Send one or clear a draft in Conversations to continue typing.`
                : `Shorten your question to ${CHAT_PROMPT_LIMIT.toLocaleString()} characters or fewer.`}
            </div>
          )}
          <form className="chat-composer-shell" onSubmit={handleFormSubmit}>
            <textarea
              ref={textareaRef}
              rows={1}
              className="chat-composer-input"
              aria-label="Ask AI prompt"
              placeholder={
                isNarrowViewport
                  ? 'Search your photos…'
                  : 'Ask about your photos, people, places, or text…'
              }
              value={promptInput}
              aria-invalid={promptTooLong}
              aria-describedby={promptTooLong || draftLimit ? 'chat-input-warning' : undefined}
              disabled={composerDisabled || draftLimit}
              onChange={(e) => {
                if (!setChatDraft(activeChatSessionId, e.target.value)) {
                  notifyError(
                    `Your draft was unchanged. Use at most ${CHAT_PROMPT_LIMIT.toLocaleString()} characters.`,
                  );
                }
              }}
              onKeyDown={handleComposerKeyDown}
            />
            {chatSending ? (
              <button
                key="stop"
                type="button"
                className="chat-send-btn chat-stop-btn"
                aria-label="Stop"
                title="Stop generating"
                onClick={(event) => {
                  // Stop restores the draft synchronously. Cancel the click before
                  // the browser can submit it through the replacement Send button.
                  event.preventDefault();
                  abortChatPrompt();
                }}
              >
                <Square size={13} fill="currentColor" />
              </button>
            ) : (
              <button
                key="send"
                type="submit"
                className="chat-send-btn"
                aria-label="Send"
                disabled={composerDisabled || promptTooLong || !promptInput.trim()}
                title="Send (Enter)"
              >
                <ArrowUp size={16} strokeWidth={2.2} />
              </button>
            )}
          </form>
          <div className="chat-composer-hint">Enter to send · Shift+Enter for a new line</div>
        </div>
      </div>
    </div>
  );
};
