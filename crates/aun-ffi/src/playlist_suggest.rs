//! UniFFI converters for suggested playlists and suggested videos in Studio (wiki AUN-PLAYLIST-SUGGEST).

pub use aun_api::playlist_suggest::{
    PlaylistSuggestJob, PlaylistSuggestJobError, PlaylistSuggestJobStatus, PlaylistSuggestMemberPlaylist,
    PlaylistSuggestVideoPreview, PlaylistSuggestVisibility, PlaylistSuggestion, PlaylistSuggestionKind,
    PlaylistSuggestionMember, PlaylistSuggestionNumbers, PlaylistSuggestionRef, PlaylistSuggestionStatus,
    PlaylistSuggestionSummary, PlaylistSuggestionsPage, PlaylistSuggestionsQuery, SuggestedVideo,
    SuggestedVideoReason, SuggestedVideos, SuggestedVideosQuery,
};

use crate::{ApiClient, AunError};

#[uniffi::remote(Enum)]
pub enum PlaylistSuggestionKind {
    Series,
    Topic,
    Unknown,
}

#[uniffi::remote(Enum)]
pub enum PlaylistSuggestionStatus {
    Open,
    Dismissed,
}

#[uniffi::remote(Enum)]
pub enum SuggestedVideoReason {
    NextInSeries,
    MissingInSeries,
    Related,
    Unknown,
}

#[uniffi::remote(Enum)]
pub enum PlaylistSuggestVisibility {
    Public,
    Unlisted,
    Private,
    Unknown,
}

#[uniffi::remote(Enum)]
pub enum PlaylistSuggestJobStatus {
    Queued,
    Running,
    Retrying,
    Succeeded,
    Failed,
    Cancelled,
    Unknown,
}

#[uniffi::remote(Record)]
pub struct PlaylistSuggestVideoPreview {
    pub id: String,
    pub title: String,
    pub title_en: Option<String>,
    pub title_ar: Option<String>,
    pub thumbnail_url: Option<String>,
    pub duration_seconds: Option<f64>,
}

#[uniffi::remote(Record)]
pub struct PlaylistSuggestMemberPlaylist {
    pub id: String,
    pub title: String,
}

#[uniffi::remote(Record)]
pub struct PlaylistSuggestionMember {
    pub id: String,
    pub title: String,
    pub title_en: Option<String>,
    pub title_ar: Option<String>,
    pub thumbnail_url: Option<String>,
    pub duration_seconds: Option<f64>,
    pub number: Option<u64>,
    pub is_short: bool,
    pub visibility: PlaylistSuggestVisibility,
    pub is_draft: bool,
    pub scheduled_publish_at: Option<String>,
    pub playlists: Vec<PlaylistSuggestMemberPlaylist>,
}

#[uniffi::remote(Record)]
pub struct PlaylistSuggestionNumbers {
    pub first: u64,
    pub last: u64,
}

#[uniffi::remote(Record)]
pub struct PlaylistSuggestionSummary {
    pub id: String,
    pub revision: String,
    pub kind: PlaylistSuggestionKind,
    pub title: String,
    pub title_en: Option<String>,
    pub title_ar: Option<String>,
    pub member_count: u64,
    pub numbers: Option<PlaylistSuggestionNumbers>,
    pub previews: Vec<PlaylistSuggestVideoPreview>,
    pub dismissed: bool,
}

#[uniffi::remote(Record)]
pub struct PlaylistSuggestion {
    pub id: String,
    pub revision: String,
    pub kind: PlaylistSuggestionKind,
    pub title: String,
    pub title_en: Option<String>,
    pub title_ar: Option<String>,
    pub member_count: u64,
    pub numbers: Option<PlaylistSuggestionNumbers>,
    pub previews: Vec<PlaylistSuggestVideoPreview>,
    pub dismissed: bool,
    pub members: Vec<PlaylistSuggestionMember>,
    pub more_count: u64,
}

#[uniffi::remote(Record)]
pub struct PlaylistSuggestJobError {
    pub code: String,
    pub message: String,
}

#[uniffi::remote(Record)]
pub struct PlaylistSuggestJob {
    pub id: String,
    pub status: PlaylistSuggestJobStatus,
    pub created_at: String,
    pub finished_at: Option<String>,
    pub processed: u64,
    pub error: Option<PlaylistSuggestJobError>,
}

#[uniffi::remote(Record)]
pub struct PlaylistSuggestionsPage {
    pub items: Vec<PlaylistSuggestionSummary>,
    pub next_cursor: Option<String>,
    pub last_scanned_at: Option<String>,
    pub active_job: Option<PlaylistSuggestJob>,
}

#[uniffi::remote(Record)]
pub struct SuggestedVideo {
    pub video: PlaylistSuggestionMember,
    pub reason: SuggestedVideoReason,
    pub number: Option<u64>,
}

#[uniffi::remote(Record)]
pub struct SuggestedVideos {
    pub items: Vec<SuggestedVideo>,
}

#[uniffi::remote(Record)]
pub struct PlaylistSuggestionRef {
    pub id: String,
}

#[uniffi::remote(Record)]
pub struct PlaylistSuggestionsQuery {
    pub channel_id: String,
    pub status: Option<PlaylistSuggestionStatus>,
    pub cursor: Option<String>,
    pub limit: Option<u32>,
}

#[uniffi::remote(Record)]
pub struct SuggestedVideosQuery {
    pub channel_id: String,
    pub playlist_id: Option<String>,
    pub seed: Vec<String>,
    pub limit: Option<u32>,
}

/// Whether a job is still moving (poll it) or settled (list the suggestions again).
#[uniffi::export]
pub fn playlist_suggest_job_is_active(status: PlaylistSuggestJobStatus) -> bool {
    status.is_active()
}

/// One key per user action (Not now, Show again, accept, Find suggestions); keep it with the
/// payload for any retry of that action.
#[uniffi::export]
pub fn new_playlist_suggest_action_key() -> Result<String, AunError> {
    Ok(aun_api::duplicates::new_duplicate_action_key()?)
}

#[uniffi::export(async_runtime = "tokio")]
impl ApiClient {
    pub async fn playlist_suggestions_enabled(&self, channel_id: Option<String>) -> Result<bool, AunError> {
        Ok(self
            .inner
            .playlist_suggestions_enabled(channel_id.as_deref())
            .await?)
    }

    pub async fn playlist_suggestions(
        &self,
        query: PlaylistSuggestionsQuery,
    ) -> Result<PlaylistSuggestionsPage, AunError> {
        Ok(self.inner.playlist_suggestions(&query).await?)
    }

    pub async fn playlist_suggestion(
        &self,
        id: String,
        channel_id: String,
    ) -> Result<PlaylistSuggestion, AunError> {
        Ok(self.inner.playlist_suggestion(&id, &channel_id).await?)
    }

    pub async fn playlist_suggestion_dismiss(
        &self,
        id: String,
        channel_id: String,
        revision: String,
        key: String,
    ) -> Result<PlaylistSuggestionRef, AunError> {
        Ok(self
            .inner
            .playlist_suggestion_dismiss(&id, &channel_id, &revision, &key)
            .await?)
    }

    pub async fn playlist_suggestion_restore(
        &self,
        id: String,
        channel_id: String,
        key: String,
    ) -> Result<PlaylistSuggestionRef, AunError> {
        Ok(self
            .inner
            .playlist_suggestion_restore(&id, &channel_id, &key)
            .await?)
    }

    pub async fn playlist_suggestion_accept(
        &self,
        id: String,
        channel_id: String,
        playlist_id: String,
        key: String,
    ) -> Result<PlaylistSuggestionRef, AunError> {
        Ok(self
            .inner
            .playlist_suggestion_accept(&id, &channel_id, &playlist_id, &key)
            .await?)
    }

    pub async fn playlist_suggest_scan(
        &self,
        channel_id: String,
        key: String,
    ) -> Result<PlaylistSuggestJob, AunError> {
        Ok(self.inner.playlist_suggest_scan(&channel_id, &key).await?)
    }

    pub async fn playlist_suggest_job(
        &self,
        job_id: String,
        channel_id: String,
    ) -> Result<PlaylistSuggestJob, AunError> {
        Ok(self.inner.playlist_suggest_job(&job_id, &channel_id).await?)
    }

    pub async fn playlist_suggest_poll_job(
        &self,
        job: PlaylistSuggestJob,
        channel_id: String,
    ) -> Result<PlaylistSuggestJob, AunError> {
        Ok(self.inner.playlist_suggest_poll_job(job, &channel_id).await?)
    }

    pub async fn suggested_videos(&self, query: SuggestedVideosQuery) -> Result<SuggestedVideos, AunError> {
        Ok(self.inner.suggested_videos(&query).await?)
    }
}
