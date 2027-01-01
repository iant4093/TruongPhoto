import { withDeadline } from './connection';
import { duringBatchEdit } from '../store/batchEdits';
import { groupSuggestions } from './peopleMatches';
import { profileGeneration } from './profileCache';
import type {
  AdminUserView,
  AiIndexStateView,
  AiModelsDashboardResponse,
  AiTier,
  AlbumDetail,
  AlbumGrid,
  AlbumListResponse,
  AlbumShareInput,
  AlbumShareView,
  AlbumSummary,
  AppSettings,
  AssetBucketsResponse,
  AssetDetail,
  AssetListResponse,
  AlbumLinkResponse,
  TimelinePlaceholdersResponse,
  BlurryPhotosResponse,
  FaceView,
  ExportStartedResponse,
  SmartAlbumView,
  SmartAlbumsResponse,
  DuplicatesResponse,
  PublicAlbumResponse,
  RangeAssetsResponse,
  TripsResponse,
  YearInReviewResponse,
  OnThisDayResponse,
  PersonMergeSuggestionsResponse,
  TimelineLayoutResponse,
  AuthLoginResponse,
  AuthStatusResponse,
  BackupListResponse,
  BackupResult,
  ChatSessionSummary,
  ChatSessionWithMessagesResponse,
  ChatWarmupResponse,
  ClusterFacesResponse,
  CreateAdminUserRequest,
  CreateAlbumRequest,
  CreateFolderRequest,
  FolderSubfolderListResponse,
  FolderView,
  HealthResponse,
  ListAssetsParams,
  LoginRequest,
  MapClustersResponse,
  MapConfigResponse,
  MapPointsResponse,
  MeResponse,
  MediaTagView,
  MergePeopleRequest,
  MergePeopleResponse,
  PartialAppSettings,
  PersonListResponse,
  PersonSummary,
  PurgeReport,
  RebuildStacksResponse,
  ReassignFaceRequest,
  ReassignFaceResponse,
  ReindexScope,
  ScanAllResponse,
  ScanFolderResponse,
  SearchRequest,
  SearchResponse,
  SendChatMessageRequest,
  SendChatMessageResponse,
  ServerPinResponse,
  SetChatTierRequest,
  SetupInitializeRequest,
  SetupStatusResponse,
  ShareableUser,
  StackGroupResponse,
  SystemInfoResponse,
  TailscaleStatus,
  TrashListResponse,
  TrashPreview,
  UpdateAdminUserRequest,
  UpdateAiSettingsRequest,
  UpdateAlbumRequest,
  UpdateCheckResponse,
  UpdateFolderRequest,
  UpdateOverridesRequest,
  UpdatePersonRequest,
  UpdateServerPinRequest,
  UploadResponse,
  WsClientMessage,
  WsServerEvent,
} from '../types/api';

export class ApiClientError extends Error {
  readonly status: number;
  readonly code: string;
  readonly details: unknown;
  readonly retryAfterSecs: number | null;

  constructor(
    status: number,
    code: string,
    message: string,
    details: unknown = null,
    retryAfterSecs: number | null = null,
  ) {
    super(message);
    this.name = 'ApiClientError';
    this.status = status;
    this.code = code;
    this.details = details;
    this.retryAfterSecs = retryAfterSecs;
  }
}

type UnauthorizedHandler = () => void;
let unauthorizedHandler: UnauthorizedHandler | null = null;

export function setUnauthorizedHandler(cb: UnauthorizedHandler | null): void {
  unauthorizedHandler = cb;
}

function parseRetryAfter(headerValue: string | null, details: unknown): number | null {
  if (headerValue) {
    const trimmed = headerValue.trim();
    if (/^\d+$/.test(trimmed)) {
      return Number.parseInt(trimmed, 10);
    }
    const parsedDate = Date.parse(trimmed);
    if (!Number.isNaN(parsedDate)) {
      return Math.max(0, Math.ceil((parsedDate - Date.now()) / 1000));
    }
  }
  if (
    details &&
    typeof details === 'object' &&
    'retry_after_secs' in details &&
    typeof (details as { retry_after_secs?: unknown }).retry_after_secs === 'number'
  ) {
    return (details as { retry_after_secs: number }).retry_after_secs;
  }
  return null;
}

interface RequestOptions extends RequestInit {
  skipUnauthorizedHandler?: boolean;
}

async function fetchResponse(path: string, options: RequestOptions) {
  const generation = profileGeneration();
  const current = () => {
    if (options.signal?.aborted || generation !== profileGeneration())
      throw new DOMException('This request is no longer current.', 'AbortError');
  };
  const { skipUnauthorizedHandler = false, headers: customHeaders, ...init } = options;
  const headers = new Headers(customHeaders);
  if (
    init.body !== undefined &&
    !(typeof FormData !== 'undefined' && init.body instanceof FormData) &&
    !headers.has('Content-Type')
  ) {
    headers.set('Content-Type', 'application/json');
  }

  const response = await fetch(path, {
    credentials: 'include',
    ...init,
    headers,
  });

  current();
  if (!response.ok && !(response.status === 304 && headers.has('If-None-Match'))) {
    let code = response.status === 401 ? 'UNAUTHORIZED' : 'INTERNAL_ERROR';
    let message = response.statusText || `Request failed with status ${response.status}`;
    let details: unknown = null;

    const text = await response.text().catch(() => '');
    if (text) {
      try {
        const parsed = JSON.parse(text) as {
          error?: { code?: string; message?: string; details?: unknown };
        };
        if (parsed?.error) {
          if (typeof parsed.error.code === 'string') code = parsed.error.code;
          if (typeof parsed.error.message === 'string') message = parsed.error.message;
          if ('details' in parsed.error) details = parsed.error.details ?? null;
        }
      } catch {
        // Not our JSON (for example a proxy's HTML error page): show short plain text only.
        const plain = text.trim();
        message =
          plain.length <= 200 && !plain.startsWith('<')
            ? plain
            : `${response.status} ${response.statusText}`.trim();
      }
    }

    const retryAfterSecs = parseRetryAfter(response.headers.get('Retry-After'), details);
    current();
    if (response.status === 401 && !skipUnauthorizedHandler) {
      unauthorizedHandler?.();
    }
    throw new ApiClientError(response.status, code, message, details, retryAfterSecs);
  }

  return { response, current };
}

async function request<T>(path: string, options: RequestOptions = {}): Promise<T> {
  return readResponse<T>(await fetchResponse(path, options));
}

async function readResponse<T>({
  response,
  current,
}: Awaited<ReturnType<typeof fetchResponse>>): Promise<T> {
  current();
  if (response.status === 204) {
    return undefined as T;
  }

  const contentType = response.headers.get('Content-Type') ?? '';
  if (!contentType.includes('application/json')) {
    const text = await response.text();
    current();
    if (!text) return undefined as T;
    return JSON.parse(text) as T;
  }
  const data = (await response.json()) as T;
  current();
  return data;
}

// Health & System
export const getHealth = (): Promise<HealthResponse> =>
  request<HealthResponse>('/api/health', { method: 'GET' });

export const getSystemInfo = (signal?: AbortSignal): Promise<SystemInfoResponse> =>
  request<SystemInfoResponse>('/api/system/info?compact=true', { method: 'GET', signal });

// First-Run Setup
export const getSetupStatus = (signal?: AbortSignal): Promise<SetupStatusResponse> =>
  request<SetupStatusResponse>('/api/setup/status', { method: 'GET', signal });

export const initializeSetup = (req: SetupInitializeRequest): Promise<AuthLoginResponse> =>
  request<AuthLoginResponse>('/api/setup/initialize', {
    method: 'POST',
    body: JSON.stringify(req),
  });

// Auth
export const getAuthStatus = (signal?: AbortSignal): Promise<AuthStatusResponse> =>
  request<AuthStatusResponse>('/api/auth/status', {
    method: 'GET',
    signal,
    skipUnauthorizedHandler: true,
  });

export const verifyServerPin = (
  serverPin: string,
  signal?: AbortSignal,
): Promise<ServerPinResponse> =>
  request<ServerPinResponse>('/api/auth/server-pin', {
    method: 'POST',
    signal,
    body: JSON.stringify({ server_pin: serverPin }),
    skipUnauthorizedHandler: true,
  });

export const loginWithProfilePin = (
  req: LoginRequest,
  signal?: AbortSignal,
): Promise<AuthLoginResponse> =>
  request<AuthLoginResponse>('/api/auth/login', {
    method: 'POST',
    signal,
    body: JSON.stringify(req),
    skipUnauthorizedHandler: true,
  });

export const desktopBootstrap = (token: string, signal?: AbortSignal): Promise<AuthLoginResponse> =>
  request<AuthLoginResponse>('/api/auth/desktop-bootstrap', {
    method: 'POST',
    signal,
    body: JSON.stringify({ token }),
    skipUnauthorizedHandler: true,
  });

export const logout = (signal?: AbortSignal): Promise<void> =>
  request<void>('/api/auth/logout', {
    method: 'POST',
    signal,
    skipUnauthorizedHandler: true,
  });

export const getMe = (signal?: AbortSignal): Promise<MeResponse> =>
  request<MeResponse>('/api/auth/me', { method: 'GET', signal });

// Watched Folders
export const listFolders = async (signal?: AbortSignal): Promise<FolderView[]> => {
  const data = await request<{ items: FolderView[] }>('/api/folders', { method: 'GET', signal });
  return data.items;
};

export const createFolder = async (req: CreateFolderRequest): Promise<FolderView> => {
  const data = await request<{ folder: FolderView }>('/api/folders', {
    method: 'POST',
    body: JSON.stringify(req),
  });
  return data.folder;
};

export const updateFolder = async (id: string, req: UpdateFolderRequest): Promise<FolderView> => {
  const data = await request<{ folder: FolderView }>(`/api/folders/${encodeURIComponent(id)}`, {
    method: 'PATCH',
    body: JSON.stringify(req),
  });
  return data.folder;
};

export const deleteFolder = (id: string): Promise<void> =>
  request<void>(`/api/folders/${encodeURIComponent(id)}`, { method: 'DELETE' });

// Admin Users, Server PIN, Settings & Backup
export const listAdminUsers = async (signal?: AbortSignal): Promise<AdminUserView[]> => {
  const data = await request<{ items: AdminUserView[] }>('/api/admin/users', {
    method: 'GET',
    signal,
  });
  return data.items;
};

export const createAdminUser = async (req: CreateAdminUserRequest): Promise<AdminUserView> => {
  const data = await request<{ user: AdminUserView }>('/api/admin/users', {
    method: 'POST',
    body: JSON.stringify(req),
  });
  return data.user;
};

export const updateAdminUser = async (
  id: string,
  req: UpdateAdminUserRequest,
): Promise<AdminUserView> => {
  const data = await request<{ user: AdminUserView }>(
    `/api/admin/users/${encodeURIComponent(id)}`,
    {
      method: 'PATCH',
      body: JSON.stringify(req),
    },
  );
  return data.user;
};

export const deleteAdminUser = (id: string): Promise<void> =>
  request<void>(`/api/admin/users/${encodeURIComponent(id)}`, { method: 'DELETE' });

// A wrong current PIN comes back as 401: that is a form error, not a lapsed session.
export const updateServerPin = (req: UpdateServerPinRequest): Promise<void> =>
  request<void>('/api/admin/server-pin', {
    method: 'PUT',
    body: JSON.stringify(req),
    skipUnauthorizedHandler: true,
  });

export const getAdminSettings = (signal?: AbortSignal): Promise<AppSettings> =>
  request<AppSettings>('/api/admin/settings', { method: 'GET', signal });

export const updateAdminSettings = (patch: PartialAppSettings): Promise<AppSettings> =>
  request<AppSettings>('/api/admin/settings', {
    method: 'PATCH',
    body: JSON.stringify(patch),
  });

export const triggerBackup = (): Promise<BackupResult> =>
  request<BackupResult>('/api/admin/backup', { method: 'POST' });

// Library Shell Endpoints
export const listAssets = (
  params: ListAssetsParams = {},
  signal?: AbortSignal,
): Promise<AssetListResponse> => {
  const query = new URLSearchParams();
  if (params.folder_id) query.set('folder_id', params.folder_id);
  if (params.path_prefix) query.set('path_prefix', params.path_prefix);
  if (params.favorite !== undefined) query.set('favorite', String(params.favorite));
  if (params.before_ms !== undefined) query.set('before_ms', String(params.before_ms));
  if (params.cursor) query.set('cursor', params.cursor);
  if (params.limit !== undefined) query.set('limit', String(params.limit));
  if (params.collapse_stacks !== undefined) {
    query.set('collapse_stacks', String(params.collapse_stacks));
  }
  const qs = query.toString();
  return request<AssetListResponse>(qs ? `/api/assets?${qs}` : '/api/assets', {
    method: 'GET',
    signal,
  });
};

/** Only validators generated by the library server can be sent back from disk. */
function layoutTag(value: unknown): string | undefined {
  return typeof value === 'string' && /^"[0-9a-f]{1,16}-[0-9a-f]{1,16}-[0-9a-f]{1,16}"$/.test(value)
    ? value
    : undefined;
}

interface LayoutCopy {
  tag: string;
  // The read of the matching stored copy runs in parallel with validation.
  data: Promise<TimelineLayoutResponse | null>;
}

async function matchingLayout(copy: LayoutCopy): Promise<TimelineLayoutResponse | null> {
  let timeout: ReturnType<typeof setTimeout> | undefined;
  try {
    const layout = await Promise.race([
      copy.data,
      new Promise<null>((resolve) => {
        timeout = setTimeout(() => resolve(null), 500);
      }),
    ]);
    return layout?.cacheTag === copy.tag ? layout : null;
  } catch {
    return null;
  } finally {
    clearTimeout(timeout);
  }
}

/** Fetches the compact layout index for the whole timeline (same filters as `listAssets`). */
export const getTimelineLayout = async (
  params: Omit<ListAssetsParams, 'cursor' | 'limit'> = {},
  signal?: AbortSignal,
  copy?: LayoutCopy,
): Promise<TimelineLayoutResponse> => {
  const query = new URLSearchParams();
  if (params.folder_id) query.set('folder_id', params.folder_id);
  if (params.path_prefix) query.set('path_prefix', params.path_prefix);
  if (params.favorite !== undefined) query.set('favorite', String(params.favorite));
  if (params.before_ms !== undefined) query.set('before_ms', String(params.before_ms));
  if (params.collapse_stacks !== undefined) {
    query.set('collapse_stacks', String(params.collapse_stacks));
  }
  if (params.person_id) query.set('person_id', params.person_id);
  const qs = query.toString();
  const path = qs ? `/api/assets/layout?${qs}` : '/api/assets/layout';
  const tag = layoutTag(copy?.tag);
  // An ordinary HTTP cache hit still reparses the whole list. Ask for an explicit
  // 304 when we already have structured data for this view.
  let result = await fetchResponse(path, {
    method: 'GET',
    signal,
    ...(tag ? { headers: { 'If-None-Match': tag }, cache: 'no-store' as const } : {}),
  });
  if (result.response.status === 304 && tag && copy) {
    const cached = result.response.headers.get('ETag') === tag ? await matchingLayout(copy) : null;
    result.current();
    if (cached) return cached;
    // Evicted, corrupt, replaced by another tab or a stalled database. Never
    // treat a validator by itself as a photo list.
    result = await fetchResponse(path, { method: 'GET', signal, cache: 'no-store' });
  }
  const layout = await readResponse<TimelineLayoutResponse>(result);
  const received = layoutTag(result.response.headers.get('ETag'));
  if (layout && typeof layout === 'object') {
    if (received) layout.cacheTag = received;
    else delete layout.cacheTag;
  }
  return layout;
};

/** Blurred placeholders for the layout with the same filters (loaded after the layout). */
export const getTimelinePlaceholders = (
  params: Omit<ListAssetsParams, 'cursor' | 'limit'> = {},
  signal?: AbortSignal,
): Promise<TimelinePlaceholdersResponse> => {
  const query = new URLSearchParams();
  if (params.folder_id) query.set('folder_id', params.folder_id);
  if (params.path_prefix) query.set('path_prefix', params.path_prefix);
  if (params.favorite !== undefined) query.set('favorite', String(params.favorite));
  if (params.before_ms !== undefined) query.set('before_ms', String(params.before_ms));
  if (params.collapse_stacks !== undefined) {
    query.set('collapse_stacks', String(params.collapse_stacks));
  }
  if (params.person_id) query.set('person_id', params.person_id);
  const qs = query.toString();
  return request<TimelinePlaceholdersResponse>(
    qs ? `/api/assets/layout/placeholders?${qs}` : '/api/assets/layout/placeholders',
    { method: 'GET', signal },
  );
};

export const listAssetBuckets = (
  params: { folder_id?: string; path_prefix?: string; collapse_stacks?: boolean } = {},
): Promise<AssetBucketsResponse> => {
  const query = new URLSearchParams();
  if (params.folder_id) query.set('folder_id', params.folder_id);
  if (params.path_prefix) query.set('path_prefix', params.path_prefix);
  if (params.collapse_stacks !== undefined) {
    query.set('collapse_stacks', String(params.collapse_stacks));
  }
  const qs = query.toString();
  return request<AssetBucketsResponse>(qs ? `/api/assets/buckets?${qs}` : '/api/assets/buckets', {
    method: 'GET',
  });
};

export const listFolderSubfolders = (
  folderId: string,
  signal?: AbortSignal,
): Promise<FolderSubfolderListResponse> =>
  request<FolderSubfolderListResponse>(`/api/folders/${encodeURIComponent(folderId)}/subfolders`, {
    method: 'GET',
    signal,
  });

export const createStack = (
  assetIds: string[],
  coverAssetId?: string,
): Promise<StackGroupResponse> =>
  request<StackGroupResponse>('/api/stacks', {
    method: 'POST',
    body: JSON.stringify({
      asset_ids: assetIds,
      ...(coverAssetId ? { cover_asset_id: coverAssetId } : {}),
    }),
  });

export const setStackCover = (groupId: string, assetId: string): Promise<void> =>
  request<void>(`/api/stacks/${encodeURIComponent(groupId)}/cover`, {
    method: 'POST',
    body: JSON.stringify({ asset_id: assetId }),
  });

export const removeFromStack = (groupId: string, assetId: string): Promise<void> =>
  request<void>(
    `/api/stacks/${encodeURIComponent(groupId)}/members/${encodeURIComponent(assetId)}`,
    { method: 'DELETE' },
  );

export const rebuildStacks = (): Promise<RebuildStacksResponse> =>
  request<RebuildStacksResponse>('/api/admin/stacks/rebuild', { method: 'POST' });

export const listAlbums = (signal?: AbortSignal, writable = false): Promise<AlbumListResponse> =>
  timedRead(
    writable ? '/api/albums?writable=true' : '/api/albums',
    signal,
    30_000,
    'Loading albums timed out. Try again.',
  );

export const listPeople = (opts?: {
  include_hidden?: boolean;
  section?: 'people' | 'discover' | 'recurring' | 'hidden' | 'all' | 'named' | 'exact';
  q?: string;
  cursor?: string | null;
  limit?: number;
  ids?: string[];
  signal?: AbortSignal;
}): Promise<PersonListResponse> => {
  const query = new URLSearchParams();
  if (opts?.include_hidden !== undefined) {
    query.set('include_hidden', String(opts.include_hidden));
  }
  if (opts?.section) query.set('section', opts.section);
  if (opts?.limit) query.set('limit', String(opts.limit));
  if (opts?.q) query.set('q', opts.q);
  if (opts?.cursor) query.set('cursor', opts.cursor);
  if (opts?.ids) query.set('ids', opts.ids.join(','));
  const qs = query.toString();
  return readPeople<PersonListResponse>(qs ? `/api/people?${qs}` : '/api/people', opts?.signal);
};

export const listTrash = (signal?: AbortSignal): Promise<TrashListResponse> => {
  return timedRead(
    '/api/trash?preview=true',
    signal,
    45_000,
    'Loading Trash timed out. Try again.',
  );
};

// Phase 1 Media URL Helpers
export const mediaThumbUrl = (id: string, version?: number): string =>
  version !== undefined
    ? `/api/media/${encodeURIComponent(id)}/thumb?v=${version}`
    : `/api/media/${encodeURIComponent(id)}/thumb`;

export const getThumbnailVersions = (assetIds: string[], signal: AbortSignal) =>
  request<Record<string, number | null>>('/api/assets/thumbnail-versions', {
    method: 'POST',
    body: JSON.stringify({ asset_ids: assetIds }),
    signal,
  });

export const mediaPreviewUrl = (id: string): string =>
  `/api/media/${encodeURIComponent(id)}/preview`;

export const mediaOriginalUrl = (
  id: string,
  opts?: { fileRole?: string; mode?: string; download?: boolean; original?: string },
): string => {
  const query = new URLSearchParams();
  if (opts?.fileRole) query.set('file_role', opts.fileRole);
  if (opts?.mode) query.set('mode', opts.mode);
  if (opts?.download) query.set('download', '1');
  const qs = query.toString();
  const base = opts?.original || `/api/media/${encodeURIComponent(id)}/original`;
  return qs ? `${base}${base.includes('?') ? '&' : '?'}${qs}` : base;
};

export function mediaDownloadUrl(id: string, original?: string): string {
  if (!original) return mediaOriginalUrl(id, { download: true });
  return `${original}${original.includes('?') ? '&' : '?'}download=1`;
}

/**
 * Triggers a file download without opening a popup window (works in both browsers and Tauri WebViews).
 */
export function triggerAssetDownload(id: string, original?: string): void {
  if (typeof document === 'undefined') return;
  const link = document.createElement('a');
  link.href = mediaDownloadUrl(id, original);
  link.download = '';
  link.rel = 'noopener';
  link.style.display = 'none';
  document.body.appendChild(link);
  link.click();
  document.body.removeChild(link);
}

export const mediaLiveVideoUrl = (id: string): string =>
  `/api/media/${encodeURIComponent(id)}/live-video`;

export const mediaHlsUrl = (id: string): string =>
  `/api/media/${encodeURIComponent(id)}/hls/index.m3u8`;

// Phase 1 Asset Inspection, Overrides, Tags & Trash
export const getAssetDetail = (id: string, signal?: AbortSignal): Promise<AssetDetail> =>
  timedRead(
    `/api/assets/${encodeURIComponent(id)}`,
    signal,
    30_000,
    'Loading photo details timed out. Try again.',
  );

export const refreshOriginalFile = (assetId: string, fileId: string) =>
  withDeadline(
    (signal) =>
      request<{ changed: boolean }>(
        `/api/assets/${encodeURIComponent(assetId)}/files/${encodeURIComponent(fileId)}/refresh`,
        { method: 'POST', signal },
      ),
    90_000,
    'The server did not confirm the refresh. Reopen the photo to check it before trying again.',
  );

// A dropped connection must not hold the photo's edit queue forever.
// A lost response can mean a committed update. Never replay it automatically.
const saveFavorite = <T>(path: string, body: unknown) =>
  withDeadline(
    (signal) => request<T>(path, { method: 'PATCH', body: JSON.stringify(body), signal }),
    45_000,
    'The server did not confirm the favorite change. Refresh to check before retrying.',
  );

export const setAssetFavorite = (
  id: string,
  isFavorite: boolean,
): Promise<{ id: string; is_favorite: boolean }> =>
  saveFavorite<{ id: string; is_favorite: boolean }>(
    `/api/assets/${encodeURIComponent(id)}/favorite`,
    { is_favorite: isFavorite },
  );

export const updateAssetOverrides = (
  id: string,
  req: UpdateOverridesRequest,
): Promise<AssetDetail> =>
  request<AssetDetail>(`/api/assets/${encodeURIComponent(id)}/overrides`, {
    method: 'PATCH',
    body: JSON.stringify(req),
  });

export const addAssetTag = async (id: string, tag: string): Promise<MediaTagView[]> => {
  const data = await request<{ tags: MediaTagView[] }>(
    `/api/assets/${encodeURIComponent(id)}/tags`,
    {
      method: 'POST',
      body: JSON.stringify({ tag }),
    },
  );
  return data.tags;
};

export const removeAssetTag = async (id: string, tag: string): Promise<MediaTagView[]> => {
  const data = await request<{ tags: MediaTagView[] }>(
    `/api/assets/${encodeURIComponent(id)}/tags/${encodeURIComponent(tag)}`,
    { method: 'DELETE' },
  );
  return data.tags;
};

/** The server takes at most this many ids per request. */
const MAX_IDS_PER_REQUEST = 2000;

/** Keep earlier receipts if a later batch failed. Never replay a destructive request. */
async function inChunks<T, R>(
  items: readonly T[],
  send: (chunk: T[]) => Promise<R>,
  stopAfter?: (part: R) => boolean,
  retryHint = 'Check Trash before retrying.',
) {
  const generation = profileGeneration();
  const sendAll = async () => {
    const parts: R[] = [];
    for (let i = 0; i < items.length; i += MAX_IDS_PER_REQUEST) {
      if (generation !== profileGeneration())
        throw new DOMException('Profile changed', 'AbortError');
      try {
        const part = await send(items.slice(i, i + MAX_IDS_PER_REQUEST));
        parts.push(part);
        if (stopAfter?.(part)) break;
      } catch (error) {
        if (generation !== profileGeneration() || !parts.length) throw error;
        const reason = error instanceof Error ? error.message : 'Request failed.';
        return {
          parts,
          failure: `A later batch could not be confirmed. ${reason} ${retryHint}`,
        };
      }
    }
    return { parts, failure: undefined };
  };
  return items.length > MAX_IDS_PER_REQUEST ? duringBatchEdit(sendAll) : sendAll();
}

// A selection can span the entire library. Keep confirmed successes even if a
// later request fails, so the user can retry just the outstanding photos.
export async function setAssetsFavorite(
  ids: readonly string[],
  favorite: boolean,
  onProgress?: (count: number) => void,
): Promise<{ confirmed: string[]; failure?: string }> {
  let done = 0;
  const { parts, failure } = await inChunks(
    ids,
    async (chunk) => {
      const result = await saveFavorite<{ asset_ids: string[] }>('/api/assets/favorites', {
        asset_ids: chunk,
        is_favorite: favorite,
      });
      const requested = new Set(chunk);
      if (
        !Array.isArray(result.asset_ids) ||
        !result.asset_ids.every((id) => requested.delete(id))
      ) {
        throw new Error('Invalid favorites confirmation. Refresh the selection before retrying.');
      }
      done += chunk.length;
      if (done < ids.length) onProgress?.(done);
      return result.asset_ids;
    },
    undefined,
    'Retry the remaining selection.',
  );
  return { confirmed: parts.flat(), failure };
}

/**
 * Moves photos to Trash. `wholeStacks`: a timeline tile stands for its whole stack (RAW + JPG
 * and so on), so every version goes; the viewer trashes one version at a time.
 */
export const trashAssets = async (
  assetIds: string[],
  wholeStacks = false,
): Promise<TrashResult> => {
  const generation = profileGeneration();
  const sendAll = async () => {
    const parts: TrashReceipt[] = [];
    let incomplete = false;
    for (let i = 0; i < assetIds.length; i += MAX_IDS_PER_REQUEST) {
      if (generation !== profileGeneration())
        throw new DOMException('Profile changed', 'AbortError');
      try {
        parts.push(
          await request<TrashReceipt>('/api/assets/trash', {
            method: 'POST',
            body: JSON.stringify({
              asset_ids: assetIds.slice(i, i + MAX_IDS_PER_REQUEST),
              whole_stacks: wholeStacks,
            }),
          }),
        );
      } catch (error) {
        // Keep Undo for confirmed batches when a later request fails.
        if (generation !== profileGeneration() || !parts.some((p) => p.trashed_count > 0))
          throw error;
        incomplete = true;
        break;
      }
    }
    const receipts = parts.filter((p) => p.trashed_ids?.length && p.deleted_at_ms != null);
    const trashed_count = parts.reduce((n, p) => n + p.trashed_count, 0);
    return {
      trashed_count,
      ...(receipts.length ? { receipts } : {}),
      ...(incomplete ? { incomplete } : {}),
    };
  };
  return assetIds.length > MAX_IDS_PER_REQUEST ? duringBatchEdit(sendAll) : sendAll();
};

export interface TrashReceipt {
  trashed_count: number;
  trashed_ids: string[];
  deleted_at_ms: number;
}
export interface TrashResult {
  trashed_count: number;
  receipts?: TrashReceipt[];
  incomplete?: boolean;
}

export const restoreTrashAssets = async (
  assetIds: string[],
  undo_deleted_at_ms?: number,
  expected?: ReadonlyMap<string, number>,
): Promise<{ restored_count: number; failure?: string }> => {
  const { parts, failure } = await inChunks(assetIds, (chunk) =>
    request<{ restored_count: number }>('/api/trash/restore', {
      method: 'POST',
      body: JSON.stringify({
        asset_ids: chunk,
        undo_deleted_at_ms,
        expected_deleted_at_ms: expected
          ? Object.fromEntries(chunk.map((id) => [id, expected.get(id)]))
          : undefined,
      }),
    }),
  );
  return {
    restored_count: parts.reduce((n, p) => n + p.restored_count, 0),
    ...(failure ? { failure } : {}),
  };
};

type ReviewedTrashItem = Pick<TrashPreview, 'id' | 'folder_id' | 'deleted_at_ms'> & {
  allow_disk_delete: boolean;
};

/** Purge only the trash events and folder policies shown in the confirmation. */
export const purgeTrashAssets = async (
  items: readonly ReviewedTrashItem[],
): Promise<PurgeReport> => {
  const { parts, failure } = await inChunks(
    items,
    (chunk) =>
      request<PurgeReport>('/api/trash/purge', {
        method: 'POST',
        body: JSON.stringify({
          asset_ids: chunk.map((item) => item.id),
          expected: Object.fromEntries(
            chunk.map(({ id, folder_id, deleted_at_ms, allow_disk_delete }) => [
              id,
              { folder_id, deleted_at_ms, allow_disk_delete },
            ]),
          ),
        }),
      }),
    (part) => !!part.interrupted,
  );
  const errors = parts.flatMap((p) => p.partial_errors);
  if (failure) errors.unshift(failure);
  return {
    interrupted: !!failure || parts.some((part) => !!part.interrupted),
    purged_count: parts.reduce((n, p) => n + p.purged_count, 0),
    disk_deleted_files: parts.reduce((n, p) => n + p.disk_deleted_files, 0),
    db_only_assets: parts.reduce((n, p) => n + p.db_only_assets, 0),
    partial_errors: errors,
  };
};

function parseErrorBody(
  status: number,
  statusText: string,
  text: string,
  retryAfterHeader: string | null,
): ApiClientError {
  let code = status === 401 ? 'UNAUTHORIZED' : 'INTERNAL_ERROR';
  let message = statusText || `Request failed with status ${status}`;
  let details: unknown = null;

  if (text) {
    try {
      const parsed = JSON.parse(text) as {
        error?: { code?: string; message?: string; details?: unknown };
      };
      if (parsed?.error) {
        if (typeof parsed.error.code === 'string') code = parsed.error.code;
        if (typeof parsed.error.message === 'string') message = parsed.error.message;
        if ('details' in parsed.error) details = parsed.error.details ?? null;
      }
    } catch {
      message = text;
    }
  }

  const retryAfterSecs = parseRetryAfter(retryAfterHeader, details);
  return new ApiClientError(status, code, message, details, retryAfterSecs);
}

// Phase 1 Streaming Multipart Upload (XHR for upload.onprogress, fetch fallback for Node tests)
export const uploadMediaFiles = async (
  files: File[],
  opts?: { folderId?: string; onProgress?: (pct: number) => void; signal?: AbortSignal },
): Promise<UploadResponse> => {
  const formData = new FormData();
  if (opts?.folderId) {
    formData.append('folder_id', opts.folderId);
  }
  for (const file of files) {
    formData.append('files[]', file);
  }

  if (typeof XMLHttpRequest === 'undefined') {
    const res = await request<UploadResponse>('/api/uploads', {
      method: 'POST',
      body: formData,
      signal: opts?.signal,
    });
    opts?.onProgress?.(100);
    return res;
  }

  const generation = profileGeneration();
  return new Promise<UploadResponse>((resolve, reject) => {
    const xhr = new XMLHttpRequest();
    xhr.open('POST', '/api/uploads', true);
    xhr.withCredentials = true;
    const signal = opts?.signal;
    if (signal?.aborted) {
      reject(new DOMException('Upload cancelled', 'AbortError'));
      return;
    }
    const abort = () => xhr.abort();
    signal?.addEventListener('abort', abort, { once: true });
    xhr.onloadend = () => signal?.removeEventListener('abort', abort);

    xhr.upload.onprogress = (ev) => {
      if (ev.lengthComputable && ev.total > 0) {
        opts?.onProgress?.(Math.min(100, Math.round((ev.loaded / ev.total) * 100)));
      }
    };

    xhr.onload = () => {
      if (generation !== profileGeneration()) {
        reject(new DOMException('The active profile changed.', 'AbortError'));
        return;
      }
      if (xhr.status >= 200 && xhr.status < 300) {
        opts?.onProgress?.(100);
        try {
          resolve(JSON.parse(xhr.responseText || '{}') as UploadResponse);
        } catch (err) {
          reject(
            new ApiClientError(
              xhr.status,
              'INTERNAL_ERROR',
              err instanceof Error ? err.message : 'Invalid upload JSON response',
            ),
          );
        }
        return;
      }

      const apiErr = parseErrorBody(
        xhr.status,
        xhr.statusText,
        xhr.responseText,
        xhr.getResponseHeader('Retry-After'),
      );
      if (xhr.status === 401) {
        unauthorizedHandler?.();
      }
      reject(apiErr);
    };

    xhr.onerror = () => {
      reject(new ApiClientError(0, 'INTERNAL_ERROR', 'Network error while uploading media'));
    };

    xhr.onabort = () => {
      reject(new ApiClientError(0, 'INTERNAL_ERROR', 'Upload cancelled'));
    };

    try {
      xhr.send(formData);
    } catch (error) {
      signal?.removeEventListener('abort', abort);
      reject(error);
    }
  });
};

// Phase 1 Folder Scans
export const scanFolder = (id: string): Promise<ScanFolderResponse> =>
  request<ScanFolderResponse>(`/api/folders/${encodeURIComponent(id)}/scan`, {
    method: 'POST',
  });

export const scanAllFolders = (): Promise<ScanAllResponse> =>
  request<ScanAllResponse>('/api/folders/scan-all', { method: 'POST' });

// Phase 1 Albums CRUD & Sharing
export const createAlbum = async (req: CreateAlbumRequest): Promise<AlbumSummary> => {
  const data = await request<{ album: AlbumSummary }>('/api/albums', {
    method: 'POST',
    body: JSON.stringify(req),
  });
  return data.album;
};

export const getAlbumDetail = (
  id: string,
  signal?: AbortSignal,
): Promise<AlbumGrid | AlbumDetail> =>
  timedRead(
    `/api/albums/${encodeURIComponent(id)}?compact=true`,
    signal,
    45_000,
    'Loading the album timed out. Try again.',
  );

export const updateAlbum = async (id: string, req: UpdateAlbumRequest): Promise<AlbumSummary> => {
  const data = await request<{ album: AlbumSummary }>(`/api/albums/${encodeURIComponent(id)}`, {
    method: 'PATCH',
    body: JSON.stringify(req),
  });
  return data.album;
};

export const deleteAlbum = (id: string): Promise<void> =>
  request<void>(`/api/albums/${encodeURIComponent(id)}`, { method: 'DELETE' });

/** Keep the update on hold across chunks. A confirmed batch may have
 * fewer changes than submitted items (already present or already removed). */
async function editAlbumAssets(id: string, assetIds: string[], method: 'POST' | 'DELETE') {
  const path = `/api/albums/${encodeURIComponent(id)}/assets`;
  const field = method === 'POST' ? 'added_count' : 'removed_count';
  const { parts, failure } = await inChunks(
    assetIds,
    async (chunk) => {
      const result = await withDeadline(
        (signal) =>
          request<Record<typeof field, number>>(path, {
            method,
            body: JSON.stringify({ asset_ids: chunk }),
            signal,
          }),
        45_000,
        'The server did not confirm the album change. Refresh to check before retrying.',
      );
      const count = result[field];
      if (!Number.isInteger(count) || count < 0 || count > chunk.length) {
        throw new Error('Invalid album confirmation. Refresh to check before retrying.');
      }
      return { count, processed: chunk.length };
    },
    undefined,
    'Check the remaining selection before retrying.',
  );
  return {
    count: parts.reduce((sum, part) => sum + part.count, 0),
    processed: parts.reduce((sum, part) => sum + part.processed, 0),
    failure,
  };
}

export const addAlbumAssets = async (id: string, assetIds: string[]) => {
  const { count, ...receipt } = await editAlbumAssets(id, assetIds, 'POST');
  return { added_count: count, ...receipt };
};

export const removeAlbumAssets = async (id: string, assetIds: string[]) => {
  const { count, ...receipt } = await editAlbumAssets(id, assetIds, 'DELETE');
  return { removed_count: count, ...receipt };
};

export type AlbumRemoval = Awaited<ReturnType<typeof removeAlbumAssets>>;

export const replaceAlbumShares = async (
  id: string,
  shares: AlbumShareInput[],
): Promise<AlbumShareView[]> => {
  const data = await request<{ shares: AlbumShareView[] }>(
    `/api/albums/${encodeURIComponent(id)}/shares`,
    {
      method: 'PUT',
      body: JSON.stringify({ shares }),
    },
  );
  return data.shares;
};

export const listShareableUsers = async (signal?: AbortSignal): Promise<ShareableUser[]> => {
  const data = await timedRead<{ items: ShareableUser[] }>(
    '/api/users/shareable',
    signal,
    30_000,
    'Loading users timed out. Try again.',
  );
  return data.items;
};

// Phase 2 Search, People & AI Models
export const searchLibrary = (req: SearchRequest, signal?: AbortSignal): Promise<SearchResponse> =>
  request<SearchResponse>('/api/search', {
    signal,
    method: 'POST',
    body: JSON.stringify(req),
  });

export const getPerson = (id: string, signal?: AbortSignal): Promise<PersonSummary> =>
  request<PersonSummary>(`/api/people/${encodeURIComponent(id)}`, { method: 'GET', signal });

export const listPersonAssets = (
  id: string,
  params: { cursor?: string; limit?: number } = {},
): Promise<AssetListResponse> => {
  const query = new URLSearchParams();
  if (params.cursor) query.set('cursor', params.cursor);
  if (params.limit !== undefined) query.set('limit', String(params.limit));
  const qs = query.toString();
  const base = `/api/people/${encodeURIComponent(id)}/assets`;
  return request<AssetListResponse>(qs ? `${base}?${qs}` : base, { method: 'GET' });
};

export const faceThumbUrl = (faceId: string): string =>
  `/api/media/faces/${encodeURIComponent(faceId)}/thumb`;

export const updatePerson = (id: string, req: UpdatePersonRequest): Promise<PersonSummary> =>
  request<PersonSummary>(`/api/people/${encodeURIComponent(id)}`, {
    method: 'PATCH',
    body: JSON.stringify(req),
  });

export const getCachedMatchCount = async (signal: AbortSignal): Promise<number> => {
  const res = await request<PersonMergeSuggestionsResponse & { match_count?: number }>(
    '/api/people/merge-suggestions?cached_only=true&count_only=true',
    { method: 'GET', signal },
  );
  if (typeof res?.match_count === 'number') return res.match_count;
  // Desktop servers before the compact count returned all cached pairs.
  const items = Array.isArray(res?.items) ? res.items : [];
  return groupSuggestions(items).length;
};

export const getMergeSuggestions = (
  cachedOnly = false,
  signal?: AbortSignal,
): Promise<PersonMergeSuggestionsResponse> =>
  request<PersonMergeSuggestionsResponse>(
    cachedOnly ? '/api/people/merge-suggestions?cached_only=true' : '/api/people/merge-suggestions',
    { method: 'GET', signal },
  );

/** Remembers that two people are different, so they are not suggested again. */
export const dismissMergeSuggestion = (
  personA: string,
  personB: string,
  expected_versions?: Record<string, number>,
): Promise<void> =>
  request<void>('/api/people/merge-suggestions/dismiss', {
    method: 'POST',
    body: JSON.stringify({ person_a: personA, person_b: personB, expected_versions }),
  });

/** Merges people whose faces are near-identical; returns how many were merged away. */
export const mergeObviousPeople = (): Promise<{ people_merged: number }> =>
  request<{ people_merged: number }>('/api/people/merge-suggestions/auto', { method: 'POST' });

/** Photos that look like `assetId` according to the AI analysis. */
export const getSimilarAssets = (
  assetId: string,
  limit = 60,
  signal?: AbortSignal,
): Promise<SearchResponse> =>
  request<SearchResponse>(`/api/assets/${encodeURIComponent(assetId)}/similar?limit=${limit}`, {
    signal,
    method: 'GET',
  });

export const getTrips = (signal?: AbortSignal): Promise<TripsResponse> =>
  request<TripsResponse>('/api/memories/trips', { method: 'GET', signal });

export const getRangeAssets = (
  startMs: number,
  endMs: number,
  signal?: AbortSignal,
): Promise<RangeAssetsResponse> =>
  request<RangeAssetsResponse>(`/api/memories/range?start_ms=${startMs}&end_ms=${endMs}`, {
    method: 'GET',
    signal,
  });

export const getYearInReview = (
  year?: number,
  signal?: AbortSignal,
): Promise<YearInReviewResponse> =>
  request<YearInReviewResponse>(
    year === undefined
      ? '/api/memories/year-in-review'
      : `/api/memories/year-in-review?year=${year}`,
    { method: 'GET', signal },
  );

export const getAlbumLink = (albumId: string): Promise<AlbumLinkResponse> =>
  request<AlbumLinkResponse>(`/api/albums/${encodeURIComponent(albumId)}/link`, { method: 'GET' });

export const createAlbumLink = (albumId: string): Promise<AlbumLinkResponse> =>
  request<AlbumLinkResponse>(`/api/albums/${encodeURIComponent(albumId)}/link`, {
    method: 'POST',
  });

export const updateAlbumLink = (
  albumId: string,
  settings: { expires_at_ms: number | null; allow_download: boolean },
): Promise<AlbumLinkResponse> =>
  request<AlbumLinkResponse>(`/api/albums/${encodeURIComponent(albumId)}/link`, {
    method: 'PATCH',
    body: JSON.stringify(settings),
  });

export const publicOriginalUrl = (token: string, assetId: string, download = false): string =>
  `/api/public/albums/${encodeURIComponent(token)}/original/${encodeURIComponent(assetId)}${download ? '?download=1' : ''}`;

/** Unnamed groups that may be the same person as `personId`. */
export const getPersonLookalikes = (
  personId: string,
  signal?: AbortSignal,
): Promise<PersonMergeSuggestionsResponse> =>
  request<PersonMergeSuggestionsResponse>(
    `/api/people/${encodeURIComponent(personId)}/lookalikes`,
    { method: 'GET', signal },
  );

export const getBlurryPhotos = (): Promise<BlurryPhotosResponse> =>
  request<BlurryPhotosResponse>('/api/cleanup/blurry', { method: 'GET' });

export const keepBlurryPhotos = (assetIds: string[]): Promise<void> =>
  request<void>('/api/cleanup/blurry/keep', {
    method: 'POST',
    body: JSON.stringify({ asset_ids: assetIds }),
  });

export const listSmartAlbums = (): Promise<SmartAlbumsResponse> =>
  request<SmartAlbumsResponse>('/api/smart-albums', { method: 'GET' });

export const createSmartAlbum = (title: string, req: SearchRequest): Promise<SmartAlbumView> =>
  request<SmartAlbumView>('/api/smart-albums', {
    method: 'POST',
    body: JSON.stringify({ title, request: req }),
  });

export const deleteSmartAlbum = (id: string): Promise<void> =>
  request<void>(`/api/smart-albums/${encodeURIComponent(id)}`, { method: 'DELETE' });

/** Copies the originals of `assetIds` into `destDir` (desktop app only). */
export const startExport = (
  assetIds: string[],
  destDir: string,
  includeRaw: boolean,
): Promise<ExportStartedResponse> =>
  request<ExportStartedResponse>('/api/export', {
    method: 'POST',
    body: JSON.stringify({ asset_ids: assetIds, dest_dir: destDir, include_raw: includeRaw }),
  });

export interface ExportReceipt {
  job_id: number;
  status: string;
  processed: number;
  total: number;
  message: string | null;
  skipped: number[];
}

/** Read-only recovery for a lost event. Starting a second copy is always explicit. */
export const getExportReceipt = (jobId: number) =>
  withDeadline(
    (signal) => request<ExportReceipt>(`/api/export/${jobId}`, { signal, cache: 'no-store' }),
    10_000,
    'Checking the export timed out.',
  );

export const deleteAlbumLink = (albumId: string): Promise<void> =>
  request<void>(`/api/albums/${encodeURIComponent(albumId)}/link`, { method: 'DELETE' });

/** The read-only album behind a share link (no account needed). */
export const getPublicAlbum = (token: string): Promise<PublicAlbumResponse> =>
  request<PublicAlbumResponse>(`/api/public/albums/${encodeURIComponent(token)}`, {
    method: 'GET',
  });

export const publicThumbUrl = (token: string, assetId: string): string =>
  `/api/public/albums/${encodeURIComponent(token)}/thumb/${encodeURIComponent(assetId)}`;

export const publicPreviewUrl = (token: string, assetId: string): string =>
  `/api/public/albums/${encodeURIComponent(token)}/preview/${encodeURIComponent(assetId)}`;

/** Groups of photos that look the same (burst shots, re-saved or copied files). */
export async function getDuplicates(): Promise<DuplicatesResponse> {
  const data = await request<DuplicatesResponse>('/api/duplicates', { method: 'GET' });
  if (
    !Array.isArray(data?.groups) ||
    !data.groups.every(
      (group) =>
        Array.isArray(group?.items) &&
        group.items.every((asset) => typeof asset?.id === 'string') &&
        (group.sharpness == null || Array.isArray(group.sharpness)),
    )
  ) {
    throw new Error('Could not read duplicate groups. Try refreshing this list.');
  }
  return data;
}

/** Remembers that these photos are not duplicates of each other. */
export const dismissDuplicates = (assetIds: string[]): Promise<void> =>
  request<void>('/api/duplicates/dismiss', {
    method: 'POST',
    body: JSON.stringify({ asset_ids: assetIds }),
  });

/** Photos taken on `date`'s month and day in earlier years (viewer's local date). */
export const getOnThisDay = (
  date: Date = new Date(),
  signal?: AbortSignal,
): Promise<OnThisDayResponse> => {
  const query = new URLSearchParams({
    year: String(date.getFullYear()),
    month: String(date.getMonth() + 1),
    day: String(date.getDate()),
  });
  return request<OnThisDayResponse>(`/api/memories/on-this-day?${query.toString()}`, {
    method: 'GET',
    signal,
  });
};

export const mergePeople = (req: MergePeopleRequest): Promise<MergePeopleResponse> =>
  request<MergePeopleResponse>('/api/people/merge', {
    method: 'POST',
    body: JSON.stringify(req),
  });

export const reassignFace = (
  personId: string,
  faceId: string,
  req: ReassignFaceRequest,
  ignore = false,
): Promise<ReassignFaceResponse> =>
  request<ReassignFaceResponse>(
    `/api/people/${encodeURIComponent(personId)}/faces/${encodeURIComponent(faceId)}/reassign${ignore ? '?ignore=true' : ''}`,
    {
      method: 'POST',
      body: JSON.stringify(req),
    },
  );

export const triggerFaceClustering = (): Promise<ClusterFacesResponse> =>
  request<ClusterFacesResponse>('/api/people/cluster', { method: 'POST' });

export const getAiModelsDashboard = (signal?: AbortSignal): Promise<AiModelsDashboardResponse> =>
  request<AiModelsDashboardResponse>('/api/admin/ai/models', { method: 'GET', signal });

export const downloadAiModel = (modelId: string): Promise<void> =>
  request<void>(`/api/admin/ai/models/${encodeURIComponent(modelId)}/download`, {
    method: 'POST',
  });

export const cancelAiModelDownload = (modelId: string): Promise<void> =>
  request<void>(`/api/admin/ai/models/${encodeURIComponent(modelId)}/cancel`, {
    method: 'POST',
  });

export const deleteAiModel = (modelId: string): Promise<void> =>
  request<void>(`/api/admin/ai/models/${encodeURIComponent(modelId)}`, {
    method: 'DELETE',
  });

export const setAiVisionTier = (tier: AiTier): Promise<void> =>
  request<void>('/api/admin/ai/tier', {
    method: 'POST',
    body: JSON.stringify({ tier }),
  });

export const triggerAiReindex = (scope: ReindexScope): Promise<void> =>
  request<void>('/api/admin/ai/reindex', {
    method: 'POST',
    body: JSON.stringify({ scope }),
  });

export const pauseAiIndexing = (): Promise<AiIndexStateView> =>
  request<AiIndexStateView>('/api/admin/ai/pause', { method: 'POST' });

export const resumeAiIndexing = (): Promise<AiIndexStateView> =>
  request<AiIndexStateView>('/api/admin/ai/resume', { method: 'POST' });

export const updateAiSettings = (req: UpdateAiSettingsRequest): Promise<AiIndexStateView> =>
  request<AiIndexStateView>('/api/admin/ai/settings', {
    method: 'PATCH',
    body: JSON.stringify(req),
  });

// Phase 3 Conversational Search & Offline-First Map
// Keep the caller's signal separate so a timeout can offer a retry and
// closing a view stays silent. Never time out generation or edits here.
async function timedRead<T>(
  path: string,
  parent: AbortSignal | undefined,
  timeout: number,
  message: string,
  headers?: HeadersInit,
): Promise<T> {
  const controller = new AbortController();
  const cancel = () => controller.abort();
  if (parent?.aborted) cancel();
  else parent?.addEventListener('abort', cancel, { once: true });
  try {
    return await withDeadline(
      (signal) => request<T>(path, { method: 'GET', headers, signal }),
      timeout,
      message,
      controller,
    );
  } finally {
    parent?.removeEventListener('abort', cancel);
  }
}

function readHistory<T>(path: string, parent?: AbortSignal, preview = true): Promise<T> {
  return timedRead<T>(
    path,
    parent,
    15_000,
    'Reading this conversation timed out. Check your connection and try again.',
    preview ? { 'X-Chat-Preview': '1' } : undefined,
  );
}

function readPeople<T>(path: string, parent?: AbortSignal): Promise<T> {
  return timedRead<T>(
    path,
    parent,
    30_000,
    'Loading people timed out. Check your connection and try again.',
  );
}

export const listChatSessions = (before?: ChatSessionSummary | null, signal?: AbortSignal) =>
  readHistory<{ items: ChatSessionSummary[]; has_older?: boolean }>(
    '/api/chat/sessions' +
      (before
        ? `?before_ms=${before.updated_at_ms}&before_id=${encodeURIComponent(before.id)}`
        : ''),
    signal,
  );

export const createChatSession = async (
  title?: string,
  signal?: AbortSignal,
): Promise<ChatSessionSummary> => {
  const data = await request<{ session: ChatSessionSummary }>('/api/chat/sessions', {
    method: 'POST',
    body: JSON.stringify(title !== undefined ? { title } : {}),
    signal,
  });
  return data.session;
};

export const getChatSession = async (
  id: string,
  offset = 0,
  signal?: AbortSignal,
  beforeMessageId?: string,
): Promise<ChatSessionWithMessagesResponse> => {
  const params = new URLSearchParams();
  // Older hosts still understand offset. Current hosts prefer the stable anchor.
  if (offset) params.set('offset', String(offset));
  if (beforeMessageId) params.set('before_message_id', beforeMessageId);
  const page = await readHistory<ChatSessionWithMessagesResponse>(
    `/api/chat/sessions/${encodeURIComponent(id)}${params.size ? `?${params}` : ''}`,
    signal,
  );
  const more = new Set(page.more_hits);
  for (const message of page.messages) if (more.has(message.id)) message.has_more_hits = true;
  return page;
};

export const getMessageHits = (session: string, id: string, signal: AbortSignal) =>
  readHistory<import('../types/api').SearchHit[]>(
    `/api/chat/sessions/${encodeURIComponent(session)}/messages/${encodeURIComponent(id)}/hits`,
    signal,
    false,
  );

export const deleteChatSession = (id: string): Promise<void> =>
  request<void>(`/api/chat/sessions/${encodeURIComponent(id)}`, {
    method: 'DELETE',
  });

export const sendChatMessage = async (
  sessionId: string,
  content: string,
  limit?: number,
  signal?: AbortSignal,
  requestId?: string,
  personChoices?: Record<string, string>,
  afterMessageId?: string,
): Promise<SendChatMessageResponse> => {
  const tzOffsetMinutes = -new Date().getTimezoneOffset();
  const body: SendChatMessageRequest =
    limit !== undefined
      ? { content, limit, tz_offset_minutes: tzOffsetMinutes }
      : { content, tz_offset_minutes: tzOffsetMinutes };
  const data = await request<SendChatMessageResponse>(
    `/api/chat/sessions/${encodeURIComponent(sessionId)}/messages`,
    {
      method: 'POST',
      body: JSON.stringify({
        ...body,
        person_choices: personChoices,
        after_message_id: afterMessageId,
      }),
      headers: { 'X-Chat-Preview': '1', ...(requestId ? { 'X-Chat-Request': requestId } : {}) },
      signal,
    },
  );
  // New hosts send one preview and retain full matches for /hits. Preserve
  // the existing client API with a shared reference. Older hosts send both.
  const reply = data.assistant_message;
  if (reply.remaining_hit_ids?.length) reply.has_more_hits = true;
  if (!data.hits?.length) data.hits = reply.hits;
  return data;
};

export const setAiChatTier = (req: SetChatTierRequest): Promise<AiIndexStateView> =>
  request<AiIndexStateView>('/api/admin/ai/chat-tier', {
    method: 'POST',
    body: JSON.stringify(req),
  });

export const warmupChat = (): Promise<ChatWarmupResponse> =>
  request<ChatWarmupResponse>('/api/chat/warmup', {
    method: 'POST',
  });

/** Ask AI was closed or hidden: the server unloads its model once it has been idle a little. */
export const releaseChat = (): Promise<void> =>
  request<void>('/api/chat/release', {
    method: 'POST',
  });

export const checkForUpdates = (): Promise<UpdateCheckResponse> =>
  request<UpdateCheckResponse>('/api/admin/updates/check', {
    method: 'GET',
  });

export const getMapConfig = (signal?: AbortSignal): Promise<MapConfigResponse> =>
  request<MapConfigResponse>('/api/map/config', { method: 'GET', signal });

export const getMapClusters = (
  bbox: {
    min_lat: number;
    max_lat: number;
    min_lng: number;
    max_lng: number;
    zoom: number;
  },
  signal?: AbortSignal,
): Promise<MapClustersResponse> => {
  const query = new URLSearchParams({
    min_lat: String(bbox.min_lat),
    max_lat: String(bbox.max_lat),
    min_lng: String(bbox.min_lng),
    max_lng: String(bbox.max_lng),
    zoom: String(bbox.zoom),
  });
  return request<MapClustersResponse>(`/api/map/clusters?${query.toString()}`, {
    method: 'GET',
    signal,
  });
};

export const getMapPoints = (
  bbox: {
    min_lat: number;
    max_lat: number;
    min_lng: number;
    max_lng: number;
    limit?: number;
    cursor?: string;
  },
  signal?: AbortSignal,
): Promise<MapPointsResponse> => {
  const query = new URLSearchParams({
    min_lat: String(bbox.min_lat),
    max_lat: String(bbox.max_lat),
    min_lng: String(bbox.min_lng),
    max_lng: String(bbox.max_lng),
  });
  if (bbox.limit !== undefined) {
    query.set('limit', String(bbox.limit));
  }
  if (bbox.cursor) query.set('cursor', bbox.cursor);
  return request<MapPointsResponse>(`/api/map/points?${query.toString()}`, {
    method: 'GET',
    signal,
  });
};

export const mapTileUrl = (name: string): string => `/api/map/tiles/${encodeURIComponent(name)}`;

// Phase 4 Tailscale Remote HTTPS, Rolling Backups & QR SVG
export const getTailscaleStatus = (): Promise<TailscaleStatus> =>
  request<TailscaleStatus>('/api/admin/tailscale/status', { method: 'GET' });

export const enableTailscaleServe = (): Promise<TailscaleStatus> =>
  request<TailscaleStatus>('/api/admin/tailscale/enable', { method: 'POST' });

export const disableTailscaleServe = (): Promise<TailscaleStatus> =>
  request<TailscaleStatus>('/api/admin/tailscale/disable', { method: 'POST' });

export const listBackups = (signal?: AbortSignal): Promise<BackupListResponse> =>
  timedRead(
    '/api/admin/backups',
    signal,
    30_000,
    'Loading backup history timed out. Check that the drive is connected and try again.',
  );

export const systemQrUrl = (url: string): string => `/api/system/qr?url=${encodeURIComponent(url)}`;

// WebSocket Client with exponential backoff (1s -> 2s -> 4s -> 8s -> 16s -> 30s) & periodic ping
const WS_BACKOFF_MS = [1000, 2000, 4000, 8000, 16000, 30000] as const;
const WS_PING_INTERVAL_MS = 25_000;
const WS_RESPONSE_TIMEOUT_MS = 10_000;

export interface WsClientOptions {
  url?: string;
  onEvent: (event: WsServerEvent) => void;
  onConnectionChange?: (connected: boolean) => void;
  onSessionChange?: (reason: 'expired' | 'access') => void;
  onHandshakeFailure?: () => void;
}

export class WsClient {
  private readonly urlOverride?: string;
  private readonly onEvent: (event: WsServerEvent) => void;
  private readonly onConnectionChange?: (connected: boolean) => void;
  private readonly onSessionChange?: WsClientOptions['onSessionChange'];
  private readonly onHandshakeFailure?: () => void;
  private socket: WebSocket | null = null;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private pingTimer: ReturnType<typeof setInterval> | null = null;
  private responseTimer: ReturnType<typeof setTimeout> | null = null;
  private attempt = 0;
  private closedManually = false;
  private lifecycleAttached = false;

  constructor(options: WsClientOptions) {
    this.urlOverride = options.url;
    this.onEvent = options.onEvent;
    this.onConnectionChange = options.onConnectionChange;
    this.onSessionChange = options.onSessionChange;
    this.onHandshakeFailure = options.onHandshakeFailure;
  }

  private readonly handleWakeOrOnline = (): void => {
    if (this.closedManually) return;
    if (typeof document !== 'undefined' && document.visibilityState === 'hidden') return;
    if (!this.socket) {
      this.attempt = 0;
      this.clearReconnectTimer();
      this.connect();
    } else {
      this.sendPing();
    }
  };

  private attachLifecycleListeners(): void {
    if (this.lifecycleAttached || typeof window === 'undefined') return;
    this.lifecycleAttached = true;
    window.addEventListener('online', this.handleWakeOrOnline);
    if (typeof document !== 'undefined') {
      document.addEventListener('visibilitychange', this.handleWakeOrOnline);
    }
  }

  private detachLifecycleListeners(): void {
    if (!this.lifecycleAttached || typeof window === 'undefined') return;
    this.lifecycleAttached = false;
    window.removeEventListener('online', this.handleWakeOrOnline);
    if (typeof document !== 'undefined') {
      document.removeEventListener('visibilitychange', this.handleWakeOrOnline);
    }
  }

  private resolveUrl(): string {
    if (this.urlOverride) return this.urlOverride;
    if (typeof window === 'undefined' || !window.location?.host) {
      return 'ws://127.0.0.1:38420/api/ws';
    }
    const protocol = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
    return `${protocol}//${window.location.host}/api/ws`;
  }

  connect(): void {
    this.closedManually = false;
    this.clearReconnectTimer();
    this.attachLifecycleListeners();
    if (typeof WebSocket === 'undefined') return;
    if (this.socket) return;

    const ws = new WebSocket(this.resolveUrl());
    this.socket = ws;
    let opened = false;
    this.watchResponse(ws, true);

    ws.onopen = () => {
      if (this.socket !== ws) return;
      opened = true;
      this.attempt = 0;
      this.clearResponseTimer();
      this.startPing();
      this.onConnectionChange?.(true);
    };

    ws.onmessage = (event) => {
      if (this.socket !== ws || typeof event.data !== 'string') return;
      this.clearResponseTimer();
      try {
        const parsed = JSON.parse(event.data) as WsServerEvent;
        if (parsed && typeof parsed.type === 'string') {
          this.onEvent(parsed);
        }
      } catch {
        // Ignore malformed payloads
      }
    };

    ws.onerror = () => {
      // onclose will handle cleanup and reconnect scheduling
    };

    ws.onclose = (event) => {
      if (this.socket !== ws) return;
      // Match access_close() in the server. Only an explicit session close
      // should retire a profile. A dropped connection is still retryable.
      if (this.onSessionChange && (event.code === 4001 || event.code === 4003)) {
        this.disconnect();
        this.onSessionChange(event.code === 4001 ? 'expired' : 'access');
        return;
      }
      this.retryConnection(!opened);
    };
  }

  private retryConnection(failedHandshake: boolean): void {
    this.releaseSocket();
    this.onConnectionChange?.(false);
    if (failedHandshake && !this.closedManually) this.onHandshakeFailure?.();
    if (!this.closedManually && !this.socket) this.scheduleReconnect();
  }

  disconnect(): void {
    this.closedManually = true;
    this.detachLifecycleListeners();
    this.clearReconnectTimer();
    this.releaseSocket();
    this.onConnectionChange?.(false);
  }

  private releaseSocket(): void {
    this.stopPing();
    this.clearResponseTimer();
    const ws = this.socket;
    this.socket = null;
    if (ws) {
      ws.onopen = null;
      ws.onmessage = null;
      ws.onerror = null;
      ws.onclose = null;
      if (ws.readyState === WebSocket.CLOSED) return;
      try {
        ws.close();
      } catch {
        // Ignore close errors
      }
    }
  }

  sendPing(): void {
    const ws = this.socket;
    if (!ws || ws.readyState === WebSocket.CONNECTING) return;
    this.watchResponse(ws, false);
    if (ws.readyState === WebSocket.OPEN) {
      const msg: WsClientMessage = { type: 'ping' };
      ws.send(JSON.stringify(msg));
    }
  }

  // A failed handshake can stall before the first heartbeat. A browser can
  // also take minutes to report close on a dead link. Retire the old socket
  // immediately at the deadline so neither case blocks the next attempt.
  private watchResponse(ws: WebSocket, opening: boolean): void {
    if (this.responseTimer !== null) return;
    this.responseTimer = setTimeout(() => {
      if (this.socket === ws && !this.closedManually) this.retryConnection(opening);
    }, WS_RESPONSE_TIMEOUT_MS);
  }

  private clearResponseTimer(): void {
    if (this.responseTimer !== null) {
      clearTimeout(this.responseTimer);
      this.responseTimer = null;
    }
  }

  private startPing(): void {
    this.stopPing();
    this.pingTimer = setInterval(() => {
      this.sendPing();
    }, WS_PING_INTERVAL_MS);
  }

  private stopPing(): void {
    if (this.pingTimer !== null) {
      clearInterval(this.pingTimer);
      this.pingTimer = null;
    }
  }

  private clearReconnectTimer(): void {
    if (this.reconnectTimer !== null) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
  }

  private scheduleReconnect(): void {
    this.clearReconnectTimer();
    const idx = Math.min(this.attempt, WS_BACKOFF_MS.length - 1);
    const delay = WS_BACKOFF_MS[idx];
    this.attempt += 1;
    this.reconnectTimer = setTimeout(() => {
      this.reconnectTimer = null;
      if (!this.closedManually) {
        this.connect();
      }
    }, delay);
  }
}

export interface ResourcePolicy {
  mode: 'gaming' | 'balanced' | 'maximum';
  gpu_layers: number;
  cpu_threads: number;
  context: number;
  chat_idle_secs: number;
  release_on_hide: boolean;
  prefer_direct_load?: boolean;
  min_appearances: number;
  auto_merge: boolean;
  sensitivity?: 'conservative' | 'balanced' | 'aggressive';
  ram_reserve_mib?: number;
  vram_reserve_mib?: number;
  auto_gaming?: boolean;
  auto_resume?: boolean;
  game_apps?: string[];
}
export interface RuntimeStatus {
  automatic?: boolean;
  auto_supported?: boolean;
  cpu_percent?: number;
  chat_cpu_percent?: number;
  system_cpu_percent?: number;
  context?: number;
  visual?: boolean;
  reviewing?: boolean;
  analysis_available?: boolean;
  activity?: Record<
    'recognition' | 'text' | 'indexing' | 'thumbs' | 'search',
    { active: number; completed: number; last_ms: number; total_ms: number }
  >;
  active_chat_tier: AiIndexStateView['active_chat_tier'];
  mode: ResourcePolicy['mode'];
  retry_after_secs?: number;
  phase: 'basic' | 'loading' | 'working' | 'ready' | 'unloaded' | 'fallback';
  policy?: ResourcePolicy;
  idle_secs?: number;
  chat_bytes?: number;
  ram_bytes?: number;
  model?: string;
  cpu_only?: boolean;
  busy: boolean;
  pressure?: boolean;
  memory_limited?: boolean;
  direct_load?: boolean;
  buffered_load?: boolean;
  commit_free?: number;
  lighter_layers?: number;
  gpu_bytes?: number;
  gpu_free?: number;
  available_bytes?: number;
  recommended?: AiIndexStateView['active_chat_tier'];
  last_reply_ms?: number;
  analysis_sessions?: number;
  paused?: boolean;
  throttle?: string;
}
export const getRuntime = (details = false, signal?: AbortSignal, requestId?: string | null) =>
  request<RuntimeStatus>('/api/chat/runtime' + (details ? '?details=true' : '?compact=true'), {
    headers: requestId ? { 'X-Chat-Request': requestId } : undefined,
    signal,
  });
export const aiChangeUnconfirmed =
  'Could not confirm the change. Check AI status before trying again.';

// Bound the control request, never the time a model may spend answering.
// The server may complete a change if the acknowledgement gets lost.
function chatControl<T = void>(path: string, options: RequestOptions = {}) {
  return withDeadline(
    (signal) => request<T>(path, { ...options, method: 'POST', signal }),
    30_000,
    aiChangeUnconfirmed,
  );
}
export const skipChatReview = (id: string) =>
  chatControl(`/api/chat/skip-review/${encodeURIComponent(id)}`);
export const stopChat = (id: string) => chatControl(`/api/chat/stop/${encodeURIComponent(id)}`);
export const unloadAi = (hidden = false) =>
  chatControl('/api/admin/ai/unload' + (hidden ? '?hidden=true' : ''), {
    keepalive: hidden,
  });
export const setResources = (policy: Partial<ResourcePolicy>) =>
  chatControl<ResourcePolicy>('/api/admin/ai/resources', {
    body: JSON.stringify(policy),
  });
export const resolveChatPlan = (plan: import('../types/api').RouterPlan) =>
  request<SearchRequest>('/api/chat/resolve', { method: 'POST', body: JSON.stringify(plan) });

export type DetectedFace = FaceView;
export const getFaces = (asset: string, signal?: AbortSignal) =>
  readPeople<DetectedFace[]>(`/api/assets/${encodeURIComponent(asset)}/faces`, signal);
export async function getSampleFaces(id: string, signal?: AbortSignal): Promise<string[]> {
  const samples = await readPeople<unknown>(
    `/api/people/${encodeURIComponent(id)}/samples`,
    signal,
  );
  if (
    !Array.isArray(samples) ||
    !samples.every((item) => typeof item === 'string' && item.length > 0)
  ) {
    throw new Error('Could not load face samples.');
  }
  return samples;
}
export const getPeopleHistory = (signal?: AbortSignal) =>
  readPeople<[number, string] | null>('/api/people/history', signal);
export const skipPeopleUndo = (id: number) =>
  request<void>(`/api/people/history/${id}/skip`, { method: 'POST' });
export const undoPeople = (id: number) =>
  request<void>(`/api/people/undo/${id}`, { method: 'POST' });
function reviewedBatch(groups: [string, string[]][], profiles: PersonSummary[]) {
  return JSON.stringify({
    groups,
    expected_versions: Object.fromEntries(profiles.map((p) => [p.id, p.updated_at_ms])),
  });
}

export const mergeReviewedPeople = (groups: [string, string[]][], profiles: PersonSummary[]) =>
  request<{ merged: number; people: PersonSummary[] }>('/api/people/merge-batch', {
    method: 'POST',
    body: reviewedBatch(groups, profiles),
  });

export const previewPeople = (signal?: AbortSignal) =>
  request<[string, string[]][]>('/api/people/rebuild', { signal });
export const rebuildPeople = (groups: [string, string[]][], profiles: PersonSummary[]) =>
  request<number>('/api/people/rebuild', {
    method: 'POST',
    body: reviewedBatch(groups, profiles),
  });

export interface EngineProgress {
  total: number;
  vision: number;
  faces: number;
  ocr: number;
  vision_errors: number;
  face_errors: number;
  ocr_errors: number;
  pending_vectors: number;
  retrying: number;
}
export const getEngineProgress = () =>
  withDeadline(
    (signal) => request<EngineProgress>('/api/admin/ai/progress', { signal }),
    30_000,
    'Analysis counts took too long.',
  );

export interface LibraryHealth {
  assets: number;
  missing_vision_vectors: number;
  missing_face_vectors: number;
  missing_thumbnails: number;
  unreadable_thumbnails?: number;
  pending_thumbnails: number;
  empty_people: number;
  incomplete: number;
  failed: number;
  pending_writes: number;
  affected_assets: number;
  queued: number;
  reset_thumbnails: number;
}
export const checkLibraryHealth = (repair = false) =>
  request<LibraryHealth>('/api/admin/ai/health', { method: repair ? 'POST' : 'GET' });

export interface AssignmentConflict {
  asset_id: string;
  person_id: string;
  name: string | null;
  face_ids: string[];
  total: number;
}
export const getAssignmentConflicts = (offset = 0, signal?: AbortSignal) =>
  readPeople<AssignmentConflict[]>(`/api/people/assignment-conflicts?offset=${offset}`, signal);
