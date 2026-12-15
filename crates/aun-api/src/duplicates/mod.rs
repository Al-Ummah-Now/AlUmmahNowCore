//! Studio duplicate review, viewer playlist cleanup, and anonymous video resolution.

mod models;

pub use aun_common::api_error::{ApiErrorAction, ApiErrorBody, ApiErrorLanguage};
pub use models::DuplicateJob as Job;
pub use models::*;

use std::time::Duration;

use reqwest::Method;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::client::{ApiClient, AuthMode, Body, RequestSpec, encode_path, fastrand_f64};
use crate::{Error, Result};

/// Generate once per user action and retain the key and payload for any explicit retry.
pub fn new_duplicate_action_key() -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|e| Error::Internal(format!("creating action key: {e}")))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

impl JobStatus {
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
    let mut req = RequestSpec::new(method, format!("/api/v1/duplicates/{path}"), operation);
    req.auth = AuthMode::Required;
    req
}

fn query_option(req: &mut RequestSpec, key: &str, value: Option<&str>) {
    if let Some(value) = value {
        req.query.push((key.into(), value.into()));
    }
}

fn page(req: &mut RequestSpec, cursor: Option<&str>, limit: Option<u32>) {
    query_option(req, "cursor", cursor);
    if let Some(limit) = limit {
        req.query.push(("limit".into(), limit.to_string()));
    }
}

fn channel_body(channel_id: Option<&str>) -> Value {
    channel_id.map_or_else(|| json!({}), |id| json!({ "channelId": id }))
}

fn collection_path(kind: CollectionType, id: &str) -> Result<String> {
    let kind = match kind {
        CollectionType::Channel => "channel",
        CollectionType::Personal => "personal",
        CollectionType::WatchLater => "watch_later",
        CollectionType::Unknown => return Err(Error::invalid_input("unknown collection type".into())),
    };
    Ok(format!("playlists/{kind}/{}", encode_path(id)?))
}

pub(crate) fn poll_delay(base: Duration) -> Duration {
    let cap = Duration::from_secs(30);
    let lower = base.min(cap.mul_f64(0.8));
    let upper = base.mul_f64(1.25).min(cap);
    lower + (upper - lower).mul_f64(fastrand_f64())
}

impl ApiClient {
    async fn duplicate_data<T: DeserializeOwned>(&self, req: RequestSpec) -> Result<T> {
        let response: Envelope<T> = self.execute_json(req).await?;
        if !response.success {
            return Err(Error::Internal(
                "duplicate response reported failure with a success status".into(),
            ));
        }
        Ok(response.data)
    }

    async fn duplicate_post<T: DeserializeOwned>(
        &self,
        path: &str,
        operation: &str,
        key: &str,
        body: Value,
    ) -> Result<T> {
        if key.is_empty() || key.len() > 128 || !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(Error::invalid_input("invalid duplicate action key".into()));
        }
        let mut req = request(Method::POST, path, operation);
        req.idempotency_key = Some(key.into());
        req.body = Body::Json(body);
        self.duplicate_data(req).await
    }

    pub async fn duplicate_features(&self, channel_id: Option<&str>) -> Result<DuplicateFeatures> {
        let features = self.read_user_features(channel_id, true).await?;
        Ok(DuplicateFeatures {
            duplicates: features.get("duplicates").copied().unwrap_or(false),
            studio_duplicates: features.get("studioDuplicates").copied().unwrap_or(false),
        })
    }

    pub async fn duplicate_resolve(&self, video_id: &str) -> Result<DuplicateResolution> {
        let mut req = request(
            Method::GET,
            &format!("resolve/{}", encode_path(video_id)?),
            "duplicate_resolve",
        );
        req.auth = AuthMode::Anonymous;
        self.duplicate_data(req).await
    }

    pub async fn duplicate_groups(&self, query: &DuplicateGroupsQuery) -> Result<GroupsPage> {
        let mut req = request(Method::GET, "groups", "duplicate_groups");
        page(&mut req, query.cursor.as_deref(), query.limit);
        query_option(&mut req, "channelId", query.channel_id.as_deref());
        let confidence = match query.confidence {
            None => None,
            Some(Confidence::Exact) => Some("exact"),
            Some(Confidence::Likely) => Some("likely"),
            Some(Confidence::Possible) => Some("possible"),
            Some(Confidence::Unknown) => return Err(Error::invalid_input("unknown confidence".into())),
        };
        query_option(&mut req, "confidence", confidence);
        self.duplicate_data(req).await
    }

    pub async fn duplicate_group(&self, group_id: &str) -> Result<Group> {
        self.duplicate_data(request(
            Method::GET,
            &format!("groups/{}", encode_path(group_id)?),
            "duplicate_group",
        ))
        .await
    }

    pub async fn duplicate_keep(
        &self,
        group_id: &str,
        revision: &str,
        keeper_id: Option<&str>,
        key: &str,
    ) -> Result<Group> {
        self.duplicate_post(
            &format!("groups/{}/keep", encode_path(group_id)?),
            "duplicate_keep",
            key,
            json!({ "revision": revision, "keeperId": keeper_id }),
        )
        .await
    }

    pub async fn duplicate_dismiss(
        &self,
        group_id: &str,
        revision: &str,
        key: &str,
    ) -> Result<DismissedGroup> {
        self.duplicate_post(
            &format!("groups/{}/dismiss", encode_path(group_id)?),
            "duplicate_dismiss",
            key,
            json!({ "revision": revision }),
        )
        .await
    }

    pub async fn duplicate_remove(
        &self,
        group_id: &str,
        revision: &str,
        keeper_id: &str,
        remove_ids: &[String],
        key: &str,
    ) -> Result<DuplicateJob> {
        self.duplicate_post(
            &format!("groups/{}/remove", encode_path(group_id)?),
            "duplicate_remove",
            key,
            json!({ "revision": revision, "keeperId": keeper_id, "removeIds": remove_ids }),
        )
        .await
    }

    pub async fn duplicate_bulk_preview(&self, channel_id: Option<&str>, key: &str) -> Result<BulkPreview> {
        self.duplicate_post(
            "bulk/preview",
            "duplicate_bulk_preview",
            key,
            channel_body(channel_id),
        )
        .await
    }

    pub async fn duplicate_bulk_remove(&self, preview_id: &str, key: &str) -> Result<DuplicateJob> {
        self.duplicate_post(
            "bulk/remove",
            "duplicate_bulk_remove",
            key,
            json!({ "previewId": preview_id }),
        )
        .await
    }

    pub async fn duplicate_scan(&self, channel_id: Option<&str>, key: &str) -> Result<DuplicateJob> {
        self.duplicate_post("scans", "duplicate_scan", key, channel_body(channel_id))
            .await
    }

    pub async fn duplicate_job(&self, job_id: &str) -> Result<DuplicateJob> {
        self.duplicate_data(request(
            Method::GET,
            &format!("jobs/{}", encode_path(job_id)?),
            "duplicate_job",
        ))
        .await
    }

    /// Poll an existing snapshot. Dropping the future stops polling. Refresh lists after it returns.
    pub async fn duplicate_poll_job(&self, mut job: DuplicateJob) -> Result<DuplicateJob> {
        let mut delay = Duration::from_secs(2);
        while job.status.is_active() {
            tokio::time::sleep(poll_delay(delay)).await;
            job = self.duplicate_job(&job.id).await?;
            delay = (delay * 2).min(Duration::from_secs(30));
        }
        Ok(job)
    }

    pub async fn duplicate_trash(
        &self,
        channel_id: Option<&str>,
        query: &DuplicatePageQuery,
    ) -> Result<TrashPage> {
        let mut req = request(Method::GET, "trash", "duplicate_trash");
        page(&mut req, query.cursor.as_deref(), query.limit);
        query_option(&mut req, "channelId", channel_id);
        self.duplicate_data(req).await
    }

    pub async fn duplicate_restore(&self, video_id: &str, key: &str) -> Result<DuplicateJob> {
        self.duplicate_post(
            &format!("trash/{}/restore", encode_path(video_id)?),
            "duplicate_restore",
            key,
            json!({}),
        )
        .await
    }

    pub async fn duplicate_playlist_entries(
        &self,
        collection_type: CollectionType,
        collection_id: &str,
        query: &DuplicatePageQuery,
    ) -> Result<PlaylistGroupsPage> {
        let path = collection_path(collection_type, collection_id)?;
        let mut req = request(
            Method::GET,
            &format!("{path}/entries"),
            "duplicate_playlist_entries",
        );
        page(&mut req, query.cursor.as_deref(), query.limit);
        self.duplicate_data(req).await
    }

    pub async fn duplicate_playlist_remove(
        &self,
        collection_type: CollectionType,
        collection_id: &str,
        revision: &str,
        groups: &[PlaylistRemoval],
        key: &str,
    ) -> Result<DuplicateJob> {
        let path = collection_path(collection_type, collection_id)?;
        self.duplicate_post(
            &format!("{path}/remove"),
            "duplicate_playlist_remove",
            key,
            json!({ "revision": revision, "groups": groups }),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_job_backoff_keeps_jitter_at_the_cap() {
        let first = poll_delay(Duration::from_secs(2));
        assert!((Duration::from_secs(2)..=Duration::from_millis(2500)).contains(&first));
        let capped = (0..64)
            .map(|_| poll_delay(Duration::from_secs(30)))
            .collect::<Vec<_>>();
        assert!(
            capped
                .iter()
                .all(|delay| (Duration::from_secs(24)..=Duration::from_secs(30)).contains(delay))
        );
        assert!(capped.windows(2).any(|pair| pair[0] != pair[1]));
    }
}
