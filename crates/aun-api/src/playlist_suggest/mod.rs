//! Suggested playlists and suggested videos in Studio (wiki AUN-PLAYLIST-SUGGEST):
//! `/api/v1/playlist-suggestions`. Behind the `playlistSuggestions` switch: a switched-off server
//! answers 404 `feature_off` (`Error::Api` with that code).

mod models;

pub use models::*;

use std::time::Duration;

use reqwest::Method;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::client::{ApiClient, AuthMode, Body, RequestSpec, encode_path};
use crate::duplicates::poll_delay;
use crate::{Error, Result};

/// Seed ids sent with a suggested-videos request (`PLAYLIST_SUGGEST_SEED_MAX`).
pub const PLAYLIST_SUGGEST_SEED_MAX: usize = 50;

impl PlaylistSuggestJobStatus {
    /// Future, unrecognized statuses end polling so old clients can refresh and display the job.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running | Self::Retrying)
    }
}

#[derive(Deserialize)]
struct Envelope<T> {
    success: bool,
    data: T,
}

fn request(method: Method, path: &str, operation: &str) -> RequestSpec {
    let suffix = if path.is_empty() {
        String::new()
    } else {
        format!("/{path}")
    };
    let mut req = RequestSpec::new(method, format!("/api/v1/playlist-suggestions{suffix}"), operation);
    req.auth = AuthMode::Required;
    req
}

fn channel_query(req: &mut RequestSpec, channel_id: &str) -> Result<()> {
    if channel_id.is_empty() {
        return Err(Error::invalid_input("channel id is required".into()));
    }
    req.query.push(("channelId".into(), channel_id.into()));
    Ok(())
}

fn suggestion_path(id: &str, action: Option<&str>) -> Result<String> {
    let id = encode_path(id)?;
    Ok(action.map_or_else(|| id.clone(), |action| format!("{id}/{action}")))
}

impl ApiClient {
    async fn suggest_data<T: DeserializeOwned>(&self, req: RequestSpec) -> Result<T> {
        let response: Envelope<T> = self.execute_json(req).await?;
        if !response.success {
            return Err(Error::Internal(
                "playlist suggestion response reported failure with a success status".into(),
            ));
        }
        Ok(response.data)
    }

    async fn suggest_post<T: DeserializeOwned>(
        &self,
        path: &str,
        operation: &str,
        key: &str,
        body: Value,
    ) -> Result<T> {
        if key.is_empty() || key.len() > 128 || !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(Error::invalid_input(
                "invalid playlist suggestion action key".into(),
            ));
        }
        let mut req = request(Method::POST, path, operation);
        req.idempotency_key = Some(key.into());
        req.body = Body::Json(body);
        self.suggest_data(req).await
    }

    /// Whether the `playlistSuggestions` switch is on for the person (and channel).
    pub async fn playlist_suggestions_enabled(&self, channel_id: Option<&str>) -> Result<bool> {
        let features = self.read_user_features(channel_id, false).await?;
        Ok(features.get("playlistSuggestions").copied().unwrap_or(false))
    }

    pub async fn playlist_suggestions(
        &self,
        query: &PlaylistSuggestionsQuery,
    ) -> Result<PlaylistSuggestionsPage> {
        let mut req = request(Method::GET, "", "playlist_suggestions");
        channel_query(&mut req, &query.channel_id)?;
        if let Some(status) = query.status {
            let status = match status {
                PlaylistSuggestionStatus::Open => "open",
                PlaylistSuggestionStatus::Dismissed => "dismissed",
            };
            req.query.push(("status".into(), status.into()));
        }
        if let Some(cursor) = query.cursor.as_deref() {
            req.query.push(("cursor".into(), cursor.into()));
        }
        if let Some(limit) = query.limit {
            req.query.push(("limit".into(), limit.clamp(1, 50).to_string()));
        }
        self.suggest_data(req).await
    }

    pub async fn playlist_suggestion(&self, id: &str, channel_id: &str) -> Result<PlaylistSuggestion> {
        let mut req = request(Method::GET, &suggestion_path(id, None)?, "playlist_suggestion");
        channel_query(&mut req, channel_id)?;
        self.suggest_data(req).await
    }

    /// "Not now". Refused with `stale_revision` when the suggestion changed since it was shown.
    pub async fn playlist_suggestion_dismiss(
        &self,
        id: &str,
        channel_id: &str,
        revision: &str,
        key: &str,
    ) -> Result<PlaylistSuggestionRef> {
        self.suggest_post(
            &suggestion_path(id, Some("dismiss"))?,
            "playlist_suggestion_dismiss",
            key,
            json!({ "channelId": channel_id, "revision": revision }),
        )
        .await
    }

    /// "Show again".
    pub async fn playlist_suggestion_restore(
        &self,
        id: &str,
        channel_id: &str,
        key: &str,
    ) -> Result<PlaylistSuggestionRef> {
        self.suggest_post(
            &suggestion_path(id, Some("restore"))?,
            "playlist_suggestion_restore",
            key,
            json!({ "channelId": channel_id }),
        )
        .await
    }

    /// Records the playlist made from a suggestion (create it first with `playlist_create`).
    pub async fn playlist_suggestion_accept(
        &self,
        id: &str,
        channel_id: &str,
        playlist_id: &str,
        key: &str,
    ) -> Result<PlaylistSuggestionRef> {
        self.suggest_post(
            &suggestion_path(id, Some("accept"))?,
            "playlist_suggestion_accept",
            key,
            json!({ "channelId": channel_id, "playlistId": playlist_id }),
        )
        .await
    }

    /// "Find suggestions": queues a scan of the channel (202) and answers its job.
    pub async fn playlist_suggest_scan(&self, channel_id: &str, key: &str) -> Result<PlaylistSuggestJob> {
        self.suggest_post(
            "scans",
            "playlist_suggest_scan",
            key,
            json!({ "channelId": channel_id }),
        )
        .await
    }

    pub async fn playlist_suggest_job(&self, job_id: &str, channel_id: &str) -> Result<PlaylistSuggestJob> {
        let mut req = request(
            Method::GET,
            &format!("jobs/{}", encode_path(job_id)?),
            "playlist_suggest_job",
        );
        channel_query(&mut req, channel_id)?;
        self.suggest_data(req).await
    }

    /// Poll a job from two seconds with backoff and jitter, at most 30 seconds apart. Dropping the
    /// future stops polling. List the suggestions again after it returns.
    pub async fn playlist_suggest_poll_job(
        &self,
        mut job: PlaylistSuggestJob,
        channel_id: &str,
    ) -> Result<PlaylistSuggestJob> {
        let mut delay = Duration::from_secs(2);
        while job.status.is_active() {
            tokio::time::sleep(poll_delay(delay)).await;
            job = self.playlist_suggest_job(&job.id, channel_id).await?;
            delay = (delay * 2).min(Duration::from_secs(30));
        }
        Ok(job)
    }

    /// The picker's Suggested row: next in the series, missing numbers, then related videos.
    pub async fn suggested_videos(&self, query: &SuggestedVideosQuery) -> Result<SuggestedVideos> {
        let mut req = request(Method::GET, "videos", "suggested_videos");
        channel_query(&mut req, &query.channel_id)?;
        if let Some(playlist_id) = query.playlist_id.as_deref().filter(|id| !id.is_empty()) {
            req.query.push(("playlistId".into(), playlist_id.into()));
        }
        let seed: Vec<&str> = query
            .seed
            .iter()
            .map(String::as_str)
            .filter(|id| !id.is_empty())
            .collect();
        let seed = &seed[seed.len().saturating_sub(PLAYLIST_SUGGEST_SEED_MAX)..];
        if !seed.is_empty() {
            req.query.push(("seed".into(), seed.join(",")));
        }
        if let Some(limit) = query.limit {
            req.query.push(("limit".into(), limit.clamp(1, 24).to_string()));
        }
        self.suggest_data(req).await
    }
}
