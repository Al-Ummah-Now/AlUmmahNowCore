//! Wire types from the public suggested-playlists contract (AlUmmahNow `packages/shared-types`
//! `playlist-suggestions.ts`; wiki AUN-PLAYLIST-SUGGEST).

use serde::{Deserialize, Serialize};

/// A numbered series, or videos that share a topic, a speaker or a tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaylistSuggestionKind {
    Series,
    Topic,
    #[serde(other)]
    Unknown,
}

/// Which suggestions a list shows: open ones, or the ones set aside with "Not now".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaylistSuggestionStatus {
    Open,
    Dismissed,
}

/// Why the picker suggests a video.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuggestedVideoReason {
    NextInSeries,
    MissingInSeries,
    Related,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaylistSuggestVisibility {
    Public,
    Unlisted,
    Private,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaylistSuggestJobStatus {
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
pub struct PlaylistSuggestVideoPreview {
    pub id: String,
    pub title: String,
    pub title_en: Option<String>,
    pub title_ar: Option<String>,
    pub thumbnail_url: Option<String>,
    pub duration_seconds: Option<f64>,
}

/// A playlist of the channel that already holds a member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistSuggestMemberPlaylist {
    pub id: String,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistSuggestionMember {
    pub id: String,
    pub title: String,
    pub title_en: Option<String>,
    pub title_ar: Option<String>,
    pub thumbnail_url: Option<String>,
    pub duration_seconds: Option<f64>,
    /// The number in its series; none for a topic member.
    pub number: Option<u64>,
    pub is_short: bool,
    pub visibility: PlaylistSuggestVisibility,
    pub is_draft: bool,
    pub scheduled_publish_at: Option<String>,
    pub playlists: Vec<PlaylistSuggestMemberPlaylist>,
}

/// The first and last number of a series.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistSuggestionNumbers {
    pub first: u64,
    pub last: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistSuggestionSummary {
    pub id: String,
    /// Send back with dismiss, so a suggestion that changed since it was shown is refused.
    pub revision: String,
    pub kind: PlaylistSuggestionKind,
    /// The name draft; `title_en` / `title_ar` prefill the two name fields.
    pub title: String,
    pub title_en: Option<String>,
    pub title_ar: Option<String>,
    pub member_count: u64,
    pub numbers: Option<PlaylistSuggestionNumbers>,
    pub previews: Vec<PlaylistSuggestVideoPreview>,
    pub dismissed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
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
    /// In order; create the playlist with the ticked ids in this order.
    pub members: Vec<PlaylistSuggestionMember>,
    /// Members past the ones listed.
    pub more_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistSuggestJobError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistSuggestJob {
    pub id: String,
    pub status: PlaylistSuggestJobStatus,
    pub created_at: String,
    pub finished_at: Option<String>,
    pub processed: u64,
    pub error: Option<PlaylistSuggestJobError>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistSuggestionsPage {
    #[serde(deserialize_with = "crate::rows::readable")]
    pub items: Vec<PlaylistSuggestionSummary>,
    pub next_cursor: Option<String>,
    pub last_scanned_at: Option<String>,
    /// A scan still running for the channel; poll it, then list again.
    pub active_job: Option<PlaylistSuggestJob>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SuggestedVideo {
    pub video: PlaylistSuggestionMember,
    pub reason: SuggestedVideoReason,
    pub number: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SuggestedVideos {
    #[serde(deserialize_with = "crate::rows::readable")]
    pub items: Vec<SuggestedVideo>,
}

/// What dismiss, restore and accept answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistSuggestionRef {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PlaylistSuggestionsQuery {
    pub channel_id: String,
    /// Open when none.
    pub status: Option<PlaylistSuggestionStatus>,
    pub cursor: Option<String>,
    /// 1–50; the server's default (25) when none.
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SuggestedVideosQuery {
    pub channel_id: String,
    /// The playlist being edited: its videos are the seed and are left out.
    pub playlist_id: Option<String>,
    /// Picked videos (the create form); the last 50 are sent.
    pub seed: Vec<String>,
    /// 1–24; the server's default (12) when none.
    pub limit: Option<u32>,
}
