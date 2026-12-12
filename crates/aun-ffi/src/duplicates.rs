//! UniFFI converters for the Rust duplicates wire types.

pub use aun_api::duplicates::{
    BulkPreview, CollectionType, Confidence, DismissedGroup, DuplicateFeatures, DuplicateGroupsQuery,
    DuplicateJob, DuplicatePageQuery, DuplicateResolution, DuplicateVisibility, Group, GroupChannel,
    GroupSummary, GroupsPage, JobError, JobKind, JobStatus, Match, PlaylistEntry, PlaylistGroup,
    PlaylistGroupsPage, PlaylistRemoval, Signal, TrashItem, TrashPage, VideoFormat, VideoPlaylist,
    VideoPreview, VideoSummary,
};

#[uniffi::remote(Enum)]
pub enum Confidence {
    Exact,
    Likely,
    Possible,
    Unknown,
}

#[uniffi::remote(Enum)]
pub enum Signal {
    ContentHash,
    ImportSource,
    UploadFingerprint,
    TitleDuration,
    ThumbnailDuration,
    KeyframeDuration,
    RenditionDuration,
    Unknown,
}

#[uniffi::remote(Enum)]
pub enum VideoFormat {
    Video,
    Short,
    Unknown,
}

#[uniffi::remote(Enum)]
pub enum DuplicateVisibility {
    Public,
    Unlisted,
    Private,
    Unknown,
}

#[uniffi::remote(Enum)]
pub enum CollectionType {
    Channel,
    Personal,
    WatchLater,
    Unknown,
}

#[uniffi::remote(Enum)]
pub enum JobKind {
    Scan,
    Remove,
    BulkRemove,
    PlaylistRemove,
    Restore,
    Unknown,
}

#[uniffi::remote(Enum)]
pub enum JobStatus {
    Queued,
    Running,
    Retrying,
    Succeeded,
    Failed,
    Cancelled,
    Unknown,
}

#[uniffi::remote(Record)]
pub struct VideoPreview {
    pub id: String,
    pub title: String,
    pub title_en: Option<String>,
    pub title_ar: Option<String>,
    pub thumbnail_url: Option<String>,
    pub duration_seconds: Option<f64>,
}

#[uniffi::remote(Record)]
pub struct GroupChannel {
    pub id: String,
    pub name: String,
    pub name_en: Option<String>,
    pub name_ar: Option<String>,
}

#[uniffi::remote(Record)]
pub struct GroupSummary {
    pub id: String,
    pub revision: String,
    pub confidence: Confidence,
    pub signals: Vec<Signal>,
    pub suggested_keeper_id: String,
    pub pinned_keeper_id: Option<String>,
    pub keeper: VideoPreview,
    pub channels: Vec<GroupChannel>,
    pub member_count: u64,
    pub cross_channel: bool,
    pub can_remove: bool,
}

#[uniffi::remote(Record)]
pub struct Group {
    pub id: String,
    pub revision: String,
    pub confidence: Confidence,
    pub signals: Vec<Signal>,
    pub suggested_keeper_id: String,
    pub pinned_keeper_id: Option<String>,
    pub keeper: VideoPreview,
    pub channels: Vec<GroupChannel>,
    pub member_count: u64,
    pub cross_channel: bool,
    pub can_remove: bool,
    pub members: Vec<VideoSummary>,
    pub matches: Vec<Match>,
}

#[uniffi::remote(Record)]
pub struct VideoPlaylist {
    pub id: String,
    pub title: String,
    pub title_en: Option<String>,
    pub title_ar: Option<String>,
}

#[uniffi::remote(Record)]
pub struct VideoSummary {
    pub id: String,
    pub title: String,
    pub title_en: Option<String>,
    pub title_ar: Option<String>,
    pub thumbnail_url: Option<String>,
    pub duration_seconds: Option<f64>,
    pub channel_id: String,
    pub channel_name: String,
    pub channel_name_en: Option<String>,
    pub channel_name_ar: Option<String>,
    pub format: VideoFormat,
    pub size_bytes: Option<u64>,
    pub views: u64,
    pub uploaded_at: String,
    pub published_at: Option<String>,
    pub visibility: DuplicateVisibility,
    pub is_draft: bool,
    pub scheduled_publish_at: Option<String>,
    pub has_chapters: bool,
    pub can_remove: bool,
    pub caption_languages: Vec<String>,
    pub playlists: Vec<VideoPlaylist>,
}

#[uniffi::remote(Record)]
pub struct Match {
    pub left_id: String,
    pub right_id: String,
    pub confidence: Confidence,
    pub signals: Vec<Signal>,
}

#[uniffi::remote(Record)]
pub struct PlaylistGroup {
    pub video_id: String,
    pub available: bool,
    pub video: Option<VideoPreview>,
    pub suggested_keeper_entry_id: String,
    pub entries: Vec<PlaylistEntry>,
}

#[uniffi::remote(Record)]
pub struct PlaylistEntry {
    pub id: String,
    pub position: u64,
    pub added_at: Option<String>,
}

#[uniffi::remote(Record)]
pub struct DuplicateJob {
    pub id: String,
    pub kind: JobKind,
    pub status: JobStatus,
    pub channel_id: Option<String>,
    pub target_id: Option<String>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub processed: u64,
    pub total: Option<u64>,
    pub attempt: u64,
    pub error: Option<JobError>,
}

#[uniffi::remote(Record)]
pub struct JobError {
    pub code: String,
    pub message: String,
}

#[uniffi::remote(Record)]
pub struct TrashItem {
    pub video: VideoSummary,
    pub keeper_id: String,
    pub keeper_title: Option<String>,
    pub keeper_title_en: Option<String>,
    pub keeper_title_ar: Option<String>,
    pub keeper_deleted: bool,
    pub removed_at: String,
    pub restorable_until: String,
    pub can_restore: bool,
}

#[uniffi::remote(Record)]
pub struct BulkPreview {
    pub preview_id: Option<String>,
    pub group_count: u64,
    pub video_count: u64,
    pub expires_at: Option<String>,
}

#[uniffi::remote(Record)]
pub struct DuplicateResolution {
    pub target_id: String,
    pub format: VideoFormat,
    pub permanent: bool,
}

#[uniffi::remote(Record)]
pub struct GroupsPage {
    pub items: Vec<GroupSummary>,
    pub next_cursor: Option<String>,
    pub last_scanned_at: Option<String>,
    pub active_jobs: Vec<DuplicateJob>,
    pub can_bulk_remove: bool,
}

#[uniffi::remote(Record)]
pub struct TrashPage {
    pub items: Vec<TrashItem>,
    pub next_cursor: Option<String>,
    pub active_jobs: Vec<DuplicateJob>,
}

#[uniffi::remote(Record)]
pub struct PlaylistGroupsPage {
    pub items: Vec<PlaylistGroup>,
    pub revision: String,
    pub next_cursor: Option<String>,
    pub active_jobs: Vec<DuplicateJob>,
}

#[uniffi::remote(Record)]
pub struct DismissedGroup {
    pub group_id: String,
}

#[uniffi::remote(Record)]
pub struct PlaylistRemoval {
    pub video_id: String,
    pub keeper_entry_id: String,
    pub remove_entry_ids: Vec<String>,
}

#[uniffi::remote(Record)]
pub struct DuplicateFeatures {
    pub duplicates: bool,
    pub studio_duplicates: bool,
}

#[uniffi::remote(Record)]
pub struct DuplicatePageQuery {
    pub cursor: Option<String>,
    pub limit: Option<u32>,
}

#[uniffi::remote(Record)]
pub struct DuplicateGroupsQuery {
    pub channel_id: Option<String>,
    pub confidence: Option<Confidence>,
    pub cursor: Option<String>,
    pub limit: Option<u32>,
}

use crate::{ApiClient, AunError};
pub use aun_common::api_error::{ApiErrorAction, ApiErrorLanguage};

#[uniffi::remote(Enum)]
pub enum ApiErrorAction {
    Retry,
    SignIn,
    UpdateApp,
    ContactSupport,
    None,
    Unknown,
}

#[uniffi::remote(Enum)]
pub enum ApiErrorLanguage {
    En,
    Ar,
    Unknown,
}

/// Localized error metadata. The legacy error field can contain any JSON value.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ApiErrorBody {
    pub success: bool,
    pub code: String,
    pub message: String,
    pub lang: ApiErrorLanguage,
    pub action: ApiErrorAction,
    pub retry_after: Option<u64>,
    pub feature: Option<String>,
    pub reference: Option<String>,
    pub error_json: Option<String>,
    pub job_id: Option<String>,
}

impl From<aun_common::api_error::ApiErrorBody> for ApiErrorBody {
    fn from(body: aun_common::api_error::ApiErrorBody) -> Self {
        Self {
            success: body.success,
            code: body.code,
            message: body.message,
            lang: body.lang,
            action: body.action,
            retry_after: body.retry_after,
            feature: body.feature,
            reference: body.reference,
            error_json: body.error.map(|value| value.to_string()),
            job_id: body.job_id,
        }
    }
}

impl From<ApiErrorBody> for aun_common::api_error::ApiErrorBody {
    fn from(body: ApiErrorBody) -> Self {
        Self {
            success: body.success,
            code: body.code,
            message: body.message,
            lang: body.lang,
            action: body.action,
            retry_after: body.retry_after,
            feature: body.feature,
            reference: body.reference,
            error: body
                .error_json
                .map(|value| serde_json::from_str(&value).unwrap_or_else(|_| value.into())),
            job_id: body.job_id,
        }
    }
}

/// Retain this key and the original payload when retrying a user action.
#[uniffi::export]
pub fn new_duplicate_action_key() -> Result<String, AunError> {
    Ok(aun_api::duplicates::new_duplicate_action_key()?)
}

#[uniffi::export(async_runtime = "tokio")]
impl ApiClient {
    pub async fn duplicate_features(
        &self,
        channel_id: Option<String>,
    ) -> Result<DuplicateFeatures, AunError> {
        Ok(self.inner.duplicate_features(channel_id.as_deref()).await?)
    }

    pub async fn duplicate_resolve(&self, video_id: String) -> Result<DuplicateResolution, AunError> {
        Ok(self.inner.duplicate_resolve(&video_id).await?)
    }

    pub async fn duplicate_groups(&self, query: DuplicateGroupsQuery) -> Result<GroupsPage, AunError> {
        Ok(self.inner.duplicate_groups(&query).await?)
    }

    pub async fn duplicate_group(&self, group_id: String) -> Result<Group, AunError> {
        Ok(self.inner.duplicate_group(&group_id).await?)
    }

    pub async fn duplicate_keep(
        &self,
        group_id: String,
        revision: String,
        keeper_id: Option<String>,
        key: String,
    ) -> Result<Group, AunError> {
        Ok(self
            .inner
            .duplicate_keep(&group_id, &revision, keeper_id.as_deref(), &key)
            .await?)
    }

    pub async fn duplicate_dismiss(
        &self,
        group_id: String,
        revision: String,
        key: String,
    ) -> Result<DismissedGroup, AunError> {
        Ok(self.inner.duplicate_dismiss(&group_id, &revision, &key).await?)
    }

    pub async fn duplicate_remove(
        &self,
        group_id: String,
        revision: String,
        keeper_id: String,
        remove_ids: Vec<String>,
        key: String,
    ) -> Result<DuplicateJob, AunError> {
        Ok(self
            .inner
            .duplicate_remove(&group_id, &revision, &keeper_id, &remove_ids, &key)
            .await?)
    }

    pub async fn duplicate_bulk_preview(
        &self,
        channel_id: Option<String>,
        key: String,
    ) -> Result<BulkPreview, AunError> {
        Ok(self
            .inner
            .duplicate_bulk_preview(channel_id.as_deref(), &key)
            .await?)
    }

    pub async fn duplicate_bulk_remove(
        &self,
        preview_id: String,
        key: String,
    ) -> Result<DuplicateJob, AunError> {
        Ok(self.inner.duplicate_bulk_remove(&preview_id, &key).await?)
    }

    pub async fn duplicate_scan(
        &self,
        channel_id: Option<String>,
        key: String,
    ) -> Result<DuplicateJob, AunError> {
        Ok(self.inner.duplicate_scan(channel_id.as_deref(), &key).await?)
    }

    pub async fn duplicate_job(&self, job_id: String) -> Result<DuplicateJob, AunError> {
        Ok(self.inner.duplicate_job(&job_id).await?)
    }

    pub async fn duplicate_poll_job(&self, job: DuplicateJob) -> Result<DuplicateJob, AunError> {
        Ok(self.inner.duplicate_poll_job(job).await?)
    }

    pub async fn duplicate_trash(
        &self,
        channel_id: Option<String>,
        query: DuplicatePageQuery,
    ) -> Result<TrashPage, AunError> {
        Ok(self.inner.duplicate_trash(channel_id.as_deref(), &query).await?)
    }

    pub async fn duplicate_restore(&self, video_id: String, key: String) -> Result<DuplicateJob, AunError> {
        Ok(self.inner.duplicate_restore(&video_id, &key).await?)
    }

    pub async fn duplicate_playlist_entries(
        &self,
        collection_type: CollectionType,
        collection_id: String,
        query: DuplicatePageQuery,
    ) -> Result<PlaylistGroupsPage, AunError> {
        Ok(self
            .inner
            .duplicate_playlist_entries(collection_type, &collection_id, &query)
            .await?)
    }

    pub async fn duplicate_playlist_remove(
        &self,
        collection_type: CollectionType,
        collection_id: String,
        revision: String,
        groups: Vec<PlaylistRemoval>,
        key: String,
    ) -> Result<DuplicateJob, AunError> {
        Ok(self
            .inner
            .duplicate_playlist_remove(collection_type, &collection_id, &revision, &groups, &key)
            .await?)
    }
}
