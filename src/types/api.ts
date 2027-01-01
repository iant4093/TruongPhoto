// Strict TypeScript interfaces matching truongphoto-core Rust DTOs & Phase 0 API contracts.

export type Role = 'admin' | 'contributor' | 'viewer';

export type ClientKind = 'web' | 'tauri_desktop' | 'tailscale';

export type AssetKind = 'photo' | 'video' | 'live_photo' | 'motion_photo' | 'raw_jpg_stack';

export type FileRole = 'primary' | 'raw' | 'jpeg_companion' | 'live_video' | 'motion_embedded';

export type JobStatus = 'queued' | 'running' | 'completed' | 'failed' | 'cancelled';

export type AiTier = 'tier1' | 'tier2' | 'tier3';

export type ChatTier = 'tier0' | 'tier1' | 'tier2' | 'tier2_plus' | 'tier3';

/** Text in Photos model: PP-OCRv6 small (`standard`) or medium (`better`). */
export type OcrQuality = 'standard' | 'better';

export type MapTileMode = 'offline_pmtiles' | 'online_openfreemap';

export type NavTab =
  | 'timeline'
  | 'chat'
  | 'people'
  | 'albums'
  | 'favorites'
  | 'map'
  | 'memories'
  | 'duplicates'
  | 'trash'
  | 'settings';

export type ApiErrorCode =
  | 'UNAUTHORIZED'
  | 'FORBIDDEN'
  | 'DESKTOP_PIN_LOCKED'
  | 'NOT_FOUND'
  | 'ALREADY_INITIALIZED'
  | 'NOT_INITIALIZED'
  | 'CONFLICT'
  | 'VALIDATION_ERROR'
  | 'RATE_LIMITED'
  | 'INTERNAL_ERROR';

export interface ApiErrorBody {
  code: ApiErrorCode;
  message: string;
  details: Record<string, unknown> | null;
}

export interface ApiErrorEnvelope {
  error: ApiErrorBody;
}

export interface HardwareInfo {
  total_ram_bytes: number;
  cpu_cores: number;
  recommended_vision_tier: AiTier;
  recommended_chat_tier: ChatTier;
}

export interface PowerState {
  sleeping: boolean;
  display_asleep: boolean;
  session_locked: boolean;
  on_battery: boolean;
}

export interface LibraryStats {
  asset_count: number;
  folder_count: number;
  db_size_bytes: number;
  /** Whether any photo has a location (the Map is hidden while none do). */
  has_locations?: boolean;
}

export interface DefaultPathsDto {
  managed_uploads_dir: string;
  thumbnails_dir: string;
  cache_dir: string;
  backup_dir: string;
}

export interface UserPublic {
  id: string;
  username: string;
  display_name: string;
  role: Role;
  avatar_color: string;
}

export interface ProfileSummary {
  id: string;
  display_name: string;
  role: Role;
  avatar_color: string;
}

export interface AdminUserView {
  id: string;
  username: string;
  display_name: string;
  role: Role;
  avatar_color: string;
  disabled_at_ms: number | null;
  allowed_folder_ids: string[];
  created_at_ms: number;
}

export interface FolderView {
  id: string;
  name: string;
  root_path: string;
  volume_uuid: string | null;
  volume_label: string | null;
  is_managed_uploads: boolean;
  allow_disk_delete: boolean;
  is_offline: boolean;
  last_scanned_at_ms: number | null;
  asset_count: number;
  created_at_ms: number;
}

export interface AssetSummary {
  id: string;
  folder_id: string;
  kind: AssetKind;
  capture_at_ms: number;
  width: number | null;
  height: number | null;
  duration_ms: number | null;
  aspect_ratio: number | null;
  is_favorite: boolean;
  deleted_at_ms: number | null;
  thumb_rel_path: string | null;
  thumb_ready: boolean;
  title: string | null;
  rating: number | null;
  gps_lat: number | null;
  gps_lon: number | null;
  geo_city: string | null;
  geo_country: string | null;
  camera_model: string | null;
  stack_group_id?: string | null;
  stack_role?: string | null;
  stack_count?: number;
  stack_has_edited?: boolean;
  stack_has_raw?: boolean;
  /** Thumbnail version shared with the timeline. Absent until a file is ready. */
  thumb_v?: number;
  /** Average thumbnail colour (0xRRGGBB) shown while the thumbnail loads. */
  placeholder_rgb?: number | null;
  /** ThumbHash (base64) of the thumbnail, decoded into a blurred placeholder. */
  placeholder_hash?: string | null;
}

export interface StackMemberView {
  asset_id: string;
  folder_id: string;
  folder_name: string;
  rel_path: string;
  filename: string;
  extension: string;
  kind: AssetKind;
  stack_role: string;
  is_cover: boolean;
  is_raw: boolean;
  width: number | null;
  height: number | null;
  file_size: number;
  thumb_ready: boolean;
  capture_at_ms: number;
  software: string | null;
}

export interface FolderSubfolderView {
  path: string;
  name: string;
  parent_path: string | null;
  depth: number;
  asset_count: number;
}

export interface FolderSubfolderListResponse {
  items: FolderSubfolderView[];
}

export interface StackGroupResponse {
  stack_group_id: string;
}

export interface RebuildStacksResponse {
  scanned_photos: number;
  stacked_assets: number;
  stack_groups: number;
}

export interface TimelineBucket {
  year: number;
  month: number;
  count: number;
}

export interface AlbumSummary {
  id: string;
  owner_user_id: string;
  title: string;
  description: string | null;
  cover_thumb_v?: number;
  cover_asset_id: string | null;
  sort_order: string;
  asset_count: number;
  created_at_ms: number;
  updated_at_ms: number;
}

export interface PersonSummary {
  id: string;
  name: string | null;
  is_hidden: boolean;
  is_pinned: boolean;
  cover_face_id: string | null;
  face_count: number;
  created_at_ms: number;
  updated_at_ms: number;
}

export interface AppSettings {
  port: number;
  mdns_enabled: boolean;
  mdns_hostname: string;
  desktop_pin_lock: boolean;
  managed_uploads_dir: string;
  thumbnails_dir: string;
  cache_dir: string;
  cache_limit_gb: number;
  backup_dir: string;
  backup_keep_count: number;
  backup_interval_hours?: number;
  backup_vectors?: boolean;
  video_max_frames: number;
  ai_tier_vision: AiTier;
  ai_tier_chat: ChatTier;
  map_tile_mode?: MapTileMode;
  map_pmtiles_dir?: string;
  pause_on_battery?: boolean;
  cpu_throttle_percent?: number;
}

export type PartialAppSettings = Partial<AppSettings>;

export interface BackupResult {
  includes_vectors?: boolean;
  path: string;
  size_bytes: number;
  created_at_ms: number;
  pruned_files: number;
  retention_incomplete?: boolean;
}

export interface HealthResponse {
  status: string;
  version: string;
  uptime_secs: number;
  initialized: boolean;
}

export interface SystemInfoResponse {
  version: string;
  platform: string;
  arch: string;
  hostname: string;
  port: number;
  lan_urls: string[];
  mdns_enabled: boolean;
  mdns_active: boolean;
  mdns_url: string | null;
  desktop_pin_lock: boolean;
  hardware: HardwareInfo;
  stats: LibraryStats;
  power: PowerState;
  last_backup?: BackupSnapshotView | null;
  /** Why the last scheduled backup failed (administrators only). */
  backup_error?: string | null;
  throttle?: ThrottleStatus;
  tailscale_url?: string | null;
}

export interface SetupStatusResponse {
  initialized: boolean;
  is_direct_loopback: boolean;
  hardware: HardwareInfo;
  default_paths: DefaultPathsDto;
}

export interface SetupInitializeRequest {
  admin_username: string;
  admin_display_name: string;
  admin_profile_pin: string;
  server_pin: string;
  managed_uploads_dir: string;
  thumbnails_dir: string;
  cache_dir: string;
  backup_dir: string;
  initial_folder_path: string | null;
  initial_folder_name: string | null;
}

export interface AuthStatusResponse {
  initialized: boolean;
  authenticated: boolean;
  server_gate_passed: boolean;
  desktop_pin_lock: boolean;
  user: UserPublic | null;
  profiles: ProfileSummary[] | null;
}

export interface AuthLoginResponse {
  user: UserPublic;
  session_expires_at_ms: number;
}

export interface ServerPinResponse {
  profiles: ProfileSummary[];
}

export interface MeResponse {
  user: UserPublic;
  allowed_folder_ids: string[] | null;
}

export interface DesktopBootstrapInfo {
  api_base_url: string;
  desktop_bootstrap_token: string;
  port: number;
  mdns_url: string | null;
  version: string;
  platform: string;
}

export interface UpdateFeedStatus {
  available: boolean;
  version: string | null;
  notes: string | null;
}

// Request & list wrapper DTOs for REST endpoints
export interface LoginRequest {
  user_id: string;
  profile_pin: string;
  server_pin?: string | null;
}

export interface CreateFolderRequest {
  name: string;
  root_path: string;
  allow_disk_delete?: boolean;
  is_managed_uploads?: boolean;
}

export interface UpdateFolderRequest {
  name?: string;
  allow_disk_delete?: boolean;
  is_managed_uploads?: boolean;
}

export interface CreateAdminUserRequest {
  username: string;
  display_name: string;
  role: Role;
  profile_pin: string;
  avatar_color?: string;
  allowed_folder_ids?: string[];
}

export interface UpdateAdminUserRequest {
  display_name?: string;
  role?: Role;
  profile_pin?: string;
  avatar_color?: string;
  disabled?: boolean;
  allowed_folder_ids?: string[];
}

export interface UpdateServerPinRequest {
  current_server_pin: string;
  new_server_pin: string;
}

export interface ListAssetsParams {
  folder_id?: string;
  path_prefix?: string;
  favorite?: boolean;
  before_ms?: number;
  cursor?: string;
  limit?: number;
  collapse_stacks?: boolean;
  /** Only photos with a face of this person (a person's page). */
  person_id?: string;
}

/** Compact, column-oriented index of every timeline tile (`GET /api/assets/layout`). */
export interface TimelineLayoutResponse {
  /** Client-only validator for the unedited index, taken from the HTTP response. */
  cacheTag?: string;
  total_count: number;
  ids: string[];
  capture_at_ms: number[];
  /** Width / height, or 0 when unknown. */
  aspect_ratios: number[];
  /** Index into `kind_names`. */
  kinds: number[];
  kind_names: AssetKind[];
  /** Bit flags: 1 favorite, 2 stack has edited, 4 stack has RAW, 8 ThumbHash ready. */
  flags: number[];
  stack_counts: number[];
  /** Sparse tile index -> video duration in ms. */
  durations_ms: Record<string, number>;
  /** Sparse tile index -> user-set title. */
  titles: Record<string, string>;
  /** Per-tile thumbnail cache version. */
  thumb_versions?: number[];
  /** Per-tile average thumbnail colour (0xRRGGBB), null until computed. */
  placeholder_colors?: (number | null)[];
  /** Per-tile ThumbHash (base64, unpadded), null until computed. Loaded separately. */
  placeholder_hashes?: (string | null)[];
  /** Fingerprint of ordered IDs and thumbnail versions, shared with the placeholder response. */
  ids_fingerprint?: string;
}

export interface TimelinePlaceholdersResponse {
  ids_fingerprint: string;
  hashes: (string | null)[];
}

export interface OnThisDayYear {
  year: number;
  years_ago: number;
  total: number;
  items: AssetSummary[];
}

export interface OnThisDayResponse {
  month: number;
  day: number;
  years: OnThisDayYear[];
}

export interface DuplicateGroup {
  items: AssetSummary[];
  identical: boolean;
  /** Focus/detail score per item (same order as items), when computed. */
  sharpness?: (number | null)[];
}

export interface TripSummary {
  title: string;
  start_ms: number;
  end_ms: number;
  days: number;
  total: number;
  cover: AssetSummary;
}

export interface TripsResponse {
  trips: TripSummary[];
}

export interface RangeAssetsResponse {
  items: AssetSummary[];
  /** More photos fall in the range than were returned. */
  truncated?: boolean;
}

export interface NamedCount {
  name: string;
  count: number;
}

export interface YearPerson {
  person: PersonSummary;
  photos: number;
}

export interface YearInReviewResponse {
  year: number;
  years: number[];
  photos: number;
  videos: number;
  months: number[];
  top_people: YearPerson[];
  top_cameras: NamedCount[];
  top_places: NamedCount[];
  trips: TripSummary[];
  highlights: AssetSummary[];
}

export interface AlbumLinkResponse {
  token: string | null;
  /** When the link stops working (epoch ms); null = never. */
  expires_at_ms?: number | null;
  allow_download?: boolean;
  /** This computer's network addresses for building the link. */
  lan_urls?: string[];
}

export interface BlurryPhoto {
  asset: AssetSummary;
  sharpness: number;
}

export interface BlurryPhotosResponse {
  items: BlurryPhoto[];
}

export interface SmartAlbumView {
  id: string;
  title: string;
  request: SearchRequest;
  created_at_ms: number;
}

export interface SmartAlbumsResponse {
  items: SmartAlbumView[];
}

export interface ExportStartedResponse {
  job_id: number;
  total_files: number;
}

export interface PublicAlbumItem {
  id: string;
  kind: AssetKind;
  aspect_ratio: number | null;
  capture_at_ms: number;
  duration_ms: number | null;
}

export interface PublicAlbumResponse {
  title: string;
  description: string | null;
  allow_download?: boolean;
  items: PublicAlbumItem[];
}

export interface DuplicatesResponse {
  groups: DuplicateGroup[];
  total_assets: number;
  /** Groups found, including any beyond the returned (newest) ones. */
  total_groups?: number;
}

export interface AssetListResponse {
  items: AssetSummary[];
  next_cursor: string | null;
  total_count: number;
}

export interface AssetBucketsResponse {
  buckets: TimelineBucket[];
}

export interface AlbumListResponse {
  items: AlbumSummary[];
}

export interface PersonListResponse {
  next_cursor?: string | null;
  total_count?: number;
  visible_count?: number;
  small_count?: number;
  items: PersonSummary[];
}

export type TrashPreview = Pick<AssetSummary, 'id' | 'folder_id' | 'title' | 'capture_at_ms'> & {
  deleted_at_ms: number;
  allow_disk_delete?: boolean;
  purge_pending?: boolean;
  rescan_required?: boolean;
};

export interface TrashListResponse {
  items: TrashPreview[];
  total_count: number;
}

// WebSocket discriminated unions matching crates/truongphoto-core/src/ws.rs
export type WsServerEvent =
  | {
      type: 'connected';
      server_version: string;
      user_id: string;
      role: Role;
    }
  | {
      type: 'heartbeat';
      uptime_secs: number;
      process_ram_bytes: number;
      /** This app's CPU use as a percentage of the whole computer. */
      process_cpu_percent?: number;
      /** The whole computer's CPU use, in percent. */
      system_cpu_percent?: number;
      db_size_bytes: number;
      active_jobs: number;
    }
  | {
      type: 'job_progress';
      job_id: number;
      kind: string;
      status: JobStatus;
      processed: number;
      total: number | null;
      message: string | null;
    }
  | {
      type: 'favorites_changed';
      asset_ids: string[];
      is_favorite: boolean;
    }
  | {
      type: 'folder_changed';
      folder_id: string;
      action: string;
    }
  | {
      type: 'power_state_changed';
      power: PowerState;
    }
  | {
      type: 'throttle_state_changed';
      throttle: ThrottleStatus;
    }
  | {
      type: 'tailscale_status_changed';
      status: TailscaleStatus;
    }
  | {
      type: 'settings_changed';
      settings: AppSettings;
      mdns?: { active: boolean; url: string | null };
    }
  | {
      type: 'ai_state_changed';
      active_vision_tier: AiTier;
      staging_vision_tier: AiTier | null;
      paused: boolean;
    }
  | {
      type: 'pong';
    };

export type WsClientMessage = {
  type: 'ping';
};

// Phase 1 DTOs matching crates/truongphoto-core/src/models.rs & REST API contracts

export interface AssetFileView {
  id: string;
  asset_id: string;
  folder_id: string;
  rel_path: string;
  file_role: FileRole;
  mime_type: string;
  extension: string;
  file_size: number;
  mtime_ms: number;
  partial_blake3: string;
  content_identifier: string | null;
  embedded_video_offset: number | null;
  embedded_video_length: number | null;
  is_missing: boolean;
}

export interface PhotoMetaView {
  camera_make: string | null;
  camera_model: string | null;
  lens_model: string | null;
  focal_length_mm: number | null;
  focal_length_35mm: number | null;
  aperture_f: number | null;
  shutter_speed_sec: number | null;
  iso: number | null;
  orientation: number | null;
  color_space: string | null;
  gps_lat: number | null;
  gps_lon: number | null;
  gps_alt_m: number | null;
  geo_city: string | null;
  geo_admin1: string | null;
  geo_country: string | null;
  geo_country_code: string | null;
  taken_at_ms: number | null;
  software?: string | null;
  exif_modified_at_ms?: number | null;
  taken_at_has_subsec?: boolean;
}

export interface VideoMetaView {
  duration_ms: number;
  video_codec: string | null;
  audio_codec: string | null;
  fps: number | null;
  bitrate_bps: number | null;
  bit_depth: number | null;
  color_transfer: string | null;
  color_primaries: string | null;
  is_hdr: boolean;
  rotation: number;
  gps_lat: number | null;
  gps_lon: number | null;
  geo_city: string | null;
  geo_admin1: string | null;
  geo_country: string | null;
  geo_country_code: string | null;
  taken_at_ms: number | null;
}

export interface UserOverridesView {
  title: string | null;
  description: string | null;
  capture_at_ms: number | null;
  gps_lat: number | null;
  gps_lon: number | null;
  geo_city: string | null;
  geo_admin1: string | null;
  geo_country: string | null;
  geo_country_code: string | null;
  rating: number | null;
  updated_by: string | null;
  updated_at_ms: number;
}

export interface UpdateOverridesRequest {
  title?: string | null;
  description?: string | null;
  capture_at_ms?: number | null;
  gps_lat?: number | null;
  gps_lon?: number | null;
  geo_city?: string | null;
  geo_admin1?: string | null;
  geo_country?: string | null;
  geo_country_code?: string | null;
  rating?: number | null;
  /** Fields to clear back to the photo's own value (a `null` above alone means "leave as is"). */
  clear?: string[];
}

export type TagSource = 'ai' | 'user';

export type TagState = 'active' | 'rejected';

export interface MediaTagView {
  tag: string;
  source: TagSource;
  state: TagState;
  confidence: number | null;
}

export interface Histogram256 {
  r: number[];
  g: number[];
  b: number[];
  luma: number[];
}

export type PlaybackMode = 'image' | 'direct' | 'hls';

export interface PlaybackInfo {
  mode: PlaybackMode;
  direct_url: string | null;
  hls_url: string | null;
  live_video_url: string | null;
  has_raw: boolean;
  preview_url: string;
  thumb_url: string;
  original_url: string;
}

export interface AssetDetail {
  summary: AssetSummary;
  files: AssetFileView[];
  photo_meta: PhotoMetaView | null;
  video_meta: VideoMetaView | null;
  overrides: UserOverridesView | null;
  tags: MediaTagView[];
  histogram: Histogram256 | null;
  album_ids: string[];
  playback: PlaybackInfo;
  stack_members?: StackMemberView[];
}

export interface PurgeReport {
  interrupted?: boolean;
  purged_count: number;
  disk_deleted_files: number;
  db_only_assets: number;
  partial_errors: string[];
}

export interface UploadItemError {
  filename: string;
  message: string;
}

export interface UploadResponse {
  uploaded: AssetSummary[];
  errors: UploadItemError[];
}

export type AlbumSortOrder = 'capture_desc' | 'capture_asc' | 'added_desc' | 'custom';

export type AlbumSharePermission = 'view' | 'contribute';

export type AlbumPermission = 'owner' | 'admin' | 'contribute' | 'view';

export interface AlbumShareView {
  user_id: string;
  display_name: string;
  avatar_color: string;
  permission: AlbumSharePermission;
}

export interface AlbumDetail {
  album: AlbumSummary;
  permission: AlbumPermission;
  assets: AssetSummary[];
  shares: AlbumShareView[];
}

/** Older servers ignore the compact query and return the original AlbumDetail. */
export type AlbumGrid = Omit<AlbumDetail, 'assets'> & { layout: TimelineLayoutResponse };

export interface ShareableUser {
  id: string;
  display_name: string;
  avatar_color: string;
}

export interface ScanFolderResponse {
  job_id: number;
  folder_id: string;
}

export interface ScanAllResponse {
  job_ids: number[];
}

export interface ActiveJobInfo {
  job_id: number;
  kind: string;
  status: JobStatus;
  processed: number;
  total: number | null;
  message: string | null;
  updated_at_ms: number;
}

export interface CreateAlbumRequest {
  title: string;
  description?: string | null;
  asset_ids?: string[];
}

export interface UpdateAlbumRequest {
  title?: string;
  description?: string | null;
  cover_asset_id?: string | null;
  sort_order?: AlbumSortOrder | string;
}

export interface AlbumShareInput {
  user_id: string;
  permission: AlbumSharePermission;
}

// Phase 2 DTOs matching crates/truongphoto-core/src/models.rs & REST API contracts

export type SearchMode = 'hybrid' | 'semantic' | 'ocr' | 'filters';

export type PlannerMode = 'exact_simd' | 'hnsw' | 'sql_only';

export interface SearchRequest {
  cursor?: SearchCursor | null;
  query?: string | null;
  ocr_query?: string | null;
  mode?: SearchMode;
  folder_id?: string | null;
  person_ids?: string[] | null;
  match_any_person?: boolean;
  exclude_person_ids?: string[] | null;
  has_people?: boolean | null;
  min_faces?: number | null;
  max_faces?: number | null;
  tags?: string[] | null;
  camera_model?: string | null;
  lens_model?: string | null;
  focal_length_min_mm?: number | null;
  focal_length_max_mm?: number | null;
  aperture_min_f?: number | null;
  aperture_max_f?: number | null;
  iso_min?: number | null;
  iso_max?: number | null;
  shutter_speed_min_sec?: number | null;
  shutter_speed_max_sec?: number | null;
  orientation?: 'portrait' | 'landscape' | 'square' | 'panorama' | string | null;
  sort_by?: string | null;
  geo_query?: string | null;
  exclude_geo_query?: string | null;
  kind?: AssetKind | null;
  exclude_kind?: AssetKind | null;
  favorite?: boolean | null;
  date_from_ms?: number | null;
  date_to_ms?: number | null;
  limit?: number | null;
  offset?: number | null;
}

export interface SearchHit {
  asset: AssetSummary;
  score: number;
  timestamp_sec: number | null;
  match_reasons: string[];
  ocr_snippet: string | null;
}

export type SearchCursor =
  { kind: 'sql'; after: unknown } | { kind: 'ranked'; token: string; position: number };
export interface SearchResponse {
  next_cursor?: SearchCursor | null;
  partial?: boolean;
  items: SearchHit[];
  total_count: number;
  planner_mode: PlannerMode;
  elapsed_ms: number;
}

export interface FaceView {
  id: string;
  asset_id: string;
  person_id: string | null;
  person_name: string | null;
  bbox_x: number;
  bbox_y: number;
  bbox_w: number;
  bbox_h: number;
  det_score: number;
  low_quality?: boolean;
  assigned_by: string;
}

export interface UpdatePersonRequest {
  name?: string | null;
  is_hidden?: boolean | null;
  is_pinned?: boolean | null;
  cover_face_id?: string | null;
}

export interface PersonMergeSuggestion {
  keep: PersonSummary;
  merge: PersonSummary;
  similarity: number;
  /** Share (0-1) of the smaller group's faces whose closest other person is the larger one. */
  confidence?: number;
}

export interface PersonMergeSuggestionsResponse {
  items: PersonMergeSuggestion[];
}

export interface MergePeopleRequest {
  source_person_ids: string[];
  target_person_id: string;
  /** Skip anyone answered "not the same" as the target or another source ("Merge all"). */
  respect_not_same?: boolean;
  dismiss_ids?: string[];
  expected_versions?: Record<string, number>;
}

export interface MergePeopleResponse {
  merged_ids?: string[];
  person: PersonSummary;
  merged_faces: number;
}

export interface ReassignFaceRequest {
  target_person_id?: string | null;
  new_person_name?: string | null;
}

export interface ReassignFaceResponse {
  face_id: string;
  person_id: string | null;
}

export interface ClusterFacesResponse {
  clusters_created: number;
  faces_assigned: number;
  /** People merged automatically because their faces are near-identical. */
  people_merged?: number;
}

export type AiModelStatus = 'not_installed' | 'downloading' | 'installed' | 'error';

export interface AiModelView {
  id: string;
  name: string;
  role: string;
  license: string;
  hf_repo: string;
  tier: AiTier | null;
  approx_bytes: number;
  status: AiModelStatus;
  bytes_total: number;
  bytes_downloaded: number;
  error_message: string | null;
  updated_at_ms: number;
  /** Installed only via the copy shipped with the app (nothing to delete). */
  bundled?: boolean;
}

export interface AiIndexStateView {
  active_vision_tier: AiTier;
  staging_vision_tier: AiTier | null;
  paused: boolean;
  idle_unload_secs: number;
  updated_at_ms: number;
  active_chat_tier?: ChatTier;
  vlm_rerank_enabled?: boolean;
  ocr_quality?: OcrQuality;
}

export interface AiQueueStats {
  pending_assets: number;
  indexed_assets: number;
  staging_remaining: number;
}

export interface AiModelsDashboardResponse {
  ort_available: boolean;
  ort_ep: string;
  hardware: HardwareInfo;
  state: AiIndexStateView;
  models: AiModelView[];
  queue: AiQueueStats;
}

export interface SetAiTierRequest {
  tier: AiTier;
}

export type ReindexScope = 'missing' | 'all';

export interface ReindexAiRequest {
  scope?: ReindexScope;
}

export interface UpdateAiSettingsRequest {
  idle_unload_secs?: number | null;
  video_max_frames?: number | null;
  ocr_quality?: OcrQuality | null;
}

// Phase 3 DTOs matching crates/truongphoto-core/src/models.rs & REST API contracts

export interface SetChatTierRequest {
  tier: ChatTier;
  vlm_rerank_enabled?: boolean | null;
}

export interface RouterPlan {
  person_choices?: Record<string, string>;
  intent?: 'search' | 'answer' | string | null;
  semantic_query: string | null;
  ocr_terms: string | null;
  person_names: string[];
  match_any_person?: boolean;
  exclude_person_names?: string[];
  location_query: string | null;
  exclude_location_query?: string | null;
  camera_model: string | null;
  lens_model?: string | null;
  focal_length_min_mm?: number | null;
  focal_length_max_mm?: number | null;
  aperture_min_f?: number | null;
  aperture_max_f?: number | null;
  iso_min?: number | null;
  iso_max?: number | null;
  shutter_speed_min_sec?: number | null;
  shutter_speed_max_sec?: number | null;
  orientation?: 'portrait' | 'landscape' | 'square' | 'panorama' | string | null;
  has_people?: boolean | null;
  min_faces?: number | null;
  max_faces?: number | null;
  sort_by?: string | null;
  tags: string[];
  kind: AssetKind | null;
  exclude_kind?: AssetKind | null;
  favorite: boolean | null;
  date_from_ms: number | null;
  date_to_ms: number | null;
  clear_prior_filters: boolean;
  assistant_reply: string;
  follow_up_suggestions: string[];
}

export type ChatRole = 'user' | 'assistant';

export interface ChatHitRef {
  asset_id: string;
  score: number;
  timestamp_sec: number | null;
}

export interface ChatSessionSummary {
  id: string;
  title: string;
  created_at_ms: number;
  updated_at_ms: number;
}

export interface ChatSessionDetail {
  id: string;
  title: string;
  active_filters: RouterPlan;
  created_at_ms: number;
  updated_at_ms: number;
}

export interface ChatMessageView {
  has_more_hits?: boolean;
  remaining_hit_ids?: string[];
  id: string;
  session_id: string;
  role: ChatRole;
  content: string;
  plan: RouterPlan | null;
  hits: SearchHit[];
  reranked: boolean;
  planner_mode: PlannerMode | null;
  elapsed_ms: number | null;
  created_at_ms: number;
}

export interface ChatSessionWithMessagesResponse {
  more_hits?: string[];
  has_older?: boolean;
  session: ChatSessionDetail;
  messages: ChatMessageView[];
}

export interface CreateChatSessionRequest {
  title?: string | null;
}

export interface SendChatMessageRequest {
  content: string;
  limit?: number | null;
  tz_offset_minutes?: number | null;
}

export interface SendChatMessageResponse {
  user_message: ChatMessageView;
  assistant_message: ChatMessageView;
  active_filters: RouterPlan;
  hits: SearchHit[];
  total_count: number;
  planner_mode: PlannerMode;
  reranked: boolean;
  elapsed_ms: number;
}

export interface MapConfigResponse {
  tile_mode: MapTileMode;
  available_pmtiles: string[];
  pmtiles_url: string | null;
  online_style_url: string;
  total_geotagged: number;
}

export interface MapCluster {
  id: string;
  lat: number;
  lon: number;
  count: number;
  cover_thumb_v?: number;
  cover_asset_id: string;
  min_lat: number;
  max_lat: number;
  min_lon: number;
  max_lon: number;
  label: string | null;
}

export interface MapClustersResponse {
  clusters: MapCluster[];
  total_in_view: number;
}

export interface MapPointsResponse {
  items: AssetSummary[];
  total_count: number;
  next_cursor?: string;
}

// Phase 4 Tailscale, Rolling Backups & Throttling DTOs matching crates/truongphoto-core/src/models.rs

export type ThrottleReason = 'sleep' | 'battery' | 'fullscreen' | 'high_cpu';

export interface ThrottleStatus {
  active: boolean;
  reason: ThrottleReason | string | null;
  cpu_usage_percent: number;
  on_battery: boolean;
}

export interface TailscaleStatus {
  installed: boolean;
  running: boolean;
  logged_in: boolean;
  cli_path: string | null;
  magic_dns_name: string | null;
  https_certs_enabled: boolean;
  serve_active: boolean;
  https_url: string | null;
  remediation: string | null;
  last_error: string | null;
}

export interface BackupSnapshotView {
  includes_vectors?: boolean;
  filename: string;
  path: string;
  size_bytes: number;
  created_at_ms: number;
}

export interface BackupListResponse {
  directory_missing?: boolean;
  items: BackupSnapshotView[];
  backup_dir: string;
  interval_hours: number;
  keep_count: number;
}

export interface ChatWarmupResponse {
  active_chat_tier: ChatTier;
  loaded: boolean;
  warming: boolean;
}

export interface UpdateCheckResponse {
  status: 'up_to_date' | 'update_available' | 'no_releases' | 'offline';
  current_version: string;
  latest_version: string | null;
  update_available: boolean;
  release_name: string | null;
  release_notes: string | null;
  published_at: string | null;
  release_url: string;
  download_url: string | null;
  asset_name: string | null;
  repo: string;
  message: string | null;
}
