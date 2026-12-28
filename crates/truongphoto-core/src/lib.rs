//! Shared domain contracts, configuration, RBAC primitives, errors,
//! partial BLAKE3 fingerprinting, and WebSocket event schemas for TruongPhoto.

/// Compile-time application version (honors `TP_BUILD_VERSION` set by release CI,
/// falling back to `CARGO_PKG_VERSION`).
pub const APP_VERSION: &str = match option_env!("TP_BUILD_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

pub mod config;
pub mod error;
pub mod fingerprint;
pub mod layout;
pub mod models;
mod person_name;
pub mod process;
pub mod rbac;
pub mod ws;

pub use config::{
    AppSettings, DefaultPathsDto, MapTileMode, PartialAppSettings, ServerConfig, StoragePaths,
};
pub use error::{ApiErrorBody, ApiErrorCode, ApiErrorEnvelope, CoreError};
pub use fingerprint::{partial_blake3_path, partial_blake3_reader, PARTIAL_BLAKE3_CHUNK_BYTES};
pub use models::{
    AdminUserView, AiIndexStateView, AiModelStatus, AiModelView, AiModelsDashboardResponse,
    AiQueueStats, AiTier, AlbumDetail, AlbumLinkResponse, AlbumPermission, AlbumSharePermission,
    AlbumShareView, AlbumSortOrder, AlbumSummary, AssetDetail, AssetFileView, AssetIdsPayload,
    AssetKind, AssetSummary, BackupListResponse, BackupSnapshotView, BlurryPhoto,
    BlurryPhotosResponse, CacheEntryKind, ChatHitRef, ChatMessageView, ChatRole, ChatSessionDetail,
    ChatSessionSummary, ChatTier, ClientKind, ClusterFacesResponse, CreateChatSessionRequest,
    CreateSmartAlbumRequest, CreateStackRequest, DesktopBootstrapInfo, DismissDuplicatesRequest,
    DismissPersonMergeRequest, DuplicateGroup, DuplicatesResponse, ExportRequest,
    ExportStartedResponse, FaceView, FileRole, FolderRecord, FolderSubfolderView, FolderView,
    HardwareInfo, Histogram256, JobRecord, JobStatus, LibraryStats, LruCacheEntry, MapCluster,
    MapClustersResponse, MapConfigResponse, MapPointsResponse, MediaTagView, MergePeopleRequest,
    MergePeopleResponse, NamedCount, OcrQuality, OnThisDayResponse, OnThisDayYear,
    PersonMergeSuggestion, PersonMergeSuggestionsResponse, PersonSummary, PhotoMetaView,
    PlannerMode, PlaybackInfo, PlaybackMode, PowerState, ProfileSummary, PublicAlbumItem,
    PublicAlbumResponse, PurgeReport, RangeAssetsResponse, ReassignFaceRequest,
    ReassignFaceResponse, ReindexAiRequest, ReindexScope, RouterPlan, SearchHit, SearchMode,
    SearchRequest, SearchResponse, SendChatMessageRequest, SendChatMessageResponse, SessionRecord,
    SetAiTierRequest, SetChatTierRequest, SetStackCoverRequest, ShareableUser, SmartAlbumView,
    SmartAlbumsResponse, StackMemberView, TagSource, TagState, TailscaleStatus, ThrottleStatus,
    TimelineBucket, TimelineLayoutResponse, TimelinePlaceholdersResponse, TripSummary,
    TripsResponse, UpdateAiSettingsRequest, UpdateAlbumLinkRequest, UpdateFeedStatus,
    UpdateOverridesRequest, UpdatePersonRequest, UploadItemError, UploadResponse,
    UserOverridesView, UserPublic, UserRecord, VideoMetaView, YearInReviewResponse, YearPerson,
};
pub use person_name::person_lookup_key;
pub use rbac::{RbacScope, Role};
pub use ws::{WsClientMessage, WsServerEvent};
