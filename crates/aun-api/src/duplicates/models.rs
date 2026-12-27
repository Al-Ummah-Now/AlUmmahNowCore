//! Wire types from the public duplicates contract.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    Exact,
    Likely,
    Possible,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Signal {
    ContentHash,
    ImportSource,
    UploadFingerprint,
    TitleDuration,
    ThumbnailDuration,
    KeyframeDuration,
    RenditionDuration,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoFormat {
    Video,
    Short,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DuplicateVisibility {
    Public,
    Unlisted,
    Private,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectionType {
    Channel,
    Personal,
    WatchLater,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    Scan,
    Remove,
    BulkRemove,
    PlaylistRemove,
    Restore,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    Retrying,
    Succeeded,
    Failed,
    Cancelled,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoPreview {
    pub id: String,
    pub title: String,
    pub title_en: Option<String>,
    pub title_ar: Option<String>,
    pub thumbnail_url: Option<String>,
    pub duration_seconds: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupChannel {
    pub id: String,
    pub name: String,
    pub name_en: Option<String>,
    pub name_ar: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoPlaylist {
    pub id: String,
    pub title: String,
    pub title_en: Option<String>,
    pub title_ar: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Match {
    pub left_id: String,
    pub right_id: String,
    pub confidence: Confidence,
    pub signals: Vec<Signal>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistGroup {
    pub video_id: String,
    pub available: bool,
    pub video: Option<VideoPreview>,
    pub suggested_keeper_entry_id: String,
    pub entries: Vec<PlaylistEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistEntry {
    pub id: String,
    pub position: u64,
    pub added_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkPreview {
    pub preview_id: Option<String>,
    pub group_count: u64,
    pub video_count: u64,
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicateResolution {
    pub target_id: String,
    pub format: VideoFormat,
    pub permanent: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupsPage {
    #[serde(deserialize_with = "crate::rows::readable")]
    pub items: Vec<GroupSummary>,
    pub next_cursor: Option<String>,
    pub last_scanned_at: Option<String>,
    pub active_jobs: Vec<DuplicateJob>,
    pub can_bulk_remove: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrashPage {
    #[serde(deserialize_with = "crate::rows::readable")]
    pub items: Vec<TrashItem>,
    pub next_cursor: Option<String>,
    pub active_jobs: Vec<DuplicateJob>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistGroupsPage {
    #[serde(deserialize_with = "crate::rows::readable")]
    pub items: Vec<PlaylistGroup>,
    pub revision: String,
    pub next_cursor: Option<String>,
    pub active_jobs: Vec<DuplicateJob>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DismissedGroup {
    pub group_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistRemoval {
    pub video_id: String,
    pub keeper_entry_id: String,
    pub remove_entry_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicateFeatures {
    pub duplicates: bool,
    pub studio_duplicates: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DuplicatePageQuery {
    pub cursor: Option<String>,
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DuplicateGroupsQuery {
    pub channel_id: Option<String>,
    pub confidence: Option<Confidence>,
    pub cursor: Option<String>,
    pub limit: Option<u32>,
}
