#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use aun_api::client::AuthProvider;
use aun_api::playlist_suggest::*;
use aun_api::playlists::PlaylistMetadata;
use aun_api::{ApiClient, ApiConfig, Error, RetryPolicy};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use wiremock::matchers::{body_json, header, method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

fn fixtures() -> Value {
    serde_json::from_str(include_str!("fixtures/playlist_suggest.json")).unwrap()
}

fn round_trip<T: DeserializeOwned + Serialize>(value: &Value) {
    let decoded: T = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(&serde_json::to_value(decoded).unwrap(), value);
}

#[test]
fn playlist_suggest_contract_fixtures_round_trip() {
    let data = fixtures();
    round_trip::<PlaylistSuggestionsPage>(&data["page"]);
    round_trip::<PlaylistSuggestion>(&data["suggestion"]);
    round_trip::<PlaylistSuggestJob>(&data["job"]);
    round_trip::<PlaylistSuggestJob>(&data["failedJob"]);
    round_trip::<SuggestedVideos>(&data["videos"]);
}

#[test]
fn playlist_suggest_future_enum_values_are_tolerated() {
    let mut data = fixtures();
    data["suggestion"]["kind"] = json!("speaker");
    data["suggestion"]["members"][0]["visibility"] = json!("members");
    let suggestion: PlaylistSuggestion = serde_json::from_value(data["suggestion"].clone()).unwrap();
    assert_eq!(suggestion.kind, PlaylistSuggestionKind::Unknown);
    assert_eq!(
        suggestion.members[0].visibility,
        PlaylistSuggestVisibility::Unknown
    );
    assert_eq!(suggestion.members[1].playlists[0].title, "Weekend");

    data["videos"]["items"][0]["reason"] = json!("popular");
    let videos: SuggestedVideos = serde_json::from_value(data["videos"].clone()).unwrap();
    assert_eq!(videos.items[0].reason, SuggestedVideoReason::Unknown);

    data["job"]["status"] = json!("paused");
    let job: PlaylistSuggestJob = serde_json::from_value(data["job"].clone()).unwrap();
    assert_eq!(job.status, PlaylistSuggestJobStatus::Unknown);
    assert!(!job.status.is_active());
}

struct Tokens;

#[async_trait::async_trait]
impl AuthProvider for Tokens {
    async fn access_token(&self) -> Option<String> {
        Some("test".into())
    }

    async fn refresh(&self) -> aun_api::Result<Option<String>> {
        Ok(None)
    }
}

fn mock_client(server: &MockServer) -> ApiClient {
    let mut cfg = ApiConfig::new(server.uri());
    cfg.locale = Some("ar-EG".into());
    cfg.retry = RetryPolicy {
        base_delay: Duration::from_millis(1),
        ..RetryPolicy::default()
    };
    ApiClient::new(cfg).unwrap().with_auth(Arc::new(Tokens))
}

fn authenticated(req: &Request) -> bool {
    req.headers
        .get("authorization")
        .is_some_and(|value| value == "Bearer test")
}

fn success(data: &Value, status: u16) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(json!({ "success": true, "data": data }))
}

#[tokio::test]
async fn playlist_suggest_reads_match_the_contract() {
    let server = MockServer::start().await;
    let api = mock_client(&server);
    let data = fixtures();

    Mock::given(method("GET"))
        .and(path("/api/v1/playlist-suggestions"))
        .and(query_param("channelId", "ch1"))
        .and(query_param("status", "dismissed"))
        .and(query_param("cursor", "c1"))
        .and(query_param("limit", "50"))
        .and(authenticated)
        .respond_with(success(&data["page"], 200))
        .expect(1)
        .mount(&server)
        .await;
    let page = api
        .playlist_suggestions(&PlaylistSuggestionsQuery {
            channel_id: "ch1".into(),
            status: Some(PlaylistSuggestionStatus::Dismissed),
            cursor: Some("c1".into()),
            limit: Some(500),
        })
        .await
        .unwrap();
    assert_eq!(page.items.len(), 2);
    assert_eq!(
        page.items[0].numbers,
        Some(PlaylistSuggestionNumbers { first: 1, last: 3 })
    );
    assert_eq!(page.items[0].title_ar.as_deref(), Some("فقه الطهارة"));

    Mock::given(method("GET"))
        .and(path("/api/v1/playlist-suggestions/ps%2F1"))
        .and(query_param("channelId", "ch1"))
        .respond_with(success(&data["suggestion"], 200))
        .expect(1)
        .mount(&server)
        .await;
    let suggestion = api.playlist_suggestion("ps/1", "ch1").await.unwrap();
    assert_eq!(suggestion.members[0].number, Some(1));
    assert_eq!(suggestion.more_count, 1);

    // The last 50 seed ids, in order; no playlist id when none
    let seed: Vec<String> = (0..60).map(|i| format!("s{i}")).collect();
    let expected = (10..60).map(|i| format!("s{i}")).collect::<Vec<_>>().join(",");
    Mock::given(method("GET"))
        .and(path("/api/v1/playlist-suggestions/videos"))
        .and(query_param("channelId", "ch1"))
        .and(query_param("seed", expected.as_str()))
        .and(query_param("limit", "24"))
        .and(query_param_is_missing("playlistId"))
        .respond_with(success(&data["videos"], 200))
        .expect(1)
        .mount(&server)
        .await;
    let videos = api
        .suggested_videos(&SuggestedVideosQuery {
            channel_id: "ch1".into(),
            playlist_id: None,
            seed,
            limit: Some(99),
        })
        .await
        .unwrap();
    assert_eq!(videos.items[0].reason, SuggestedVideoReason::NextInSeries);

    assert!(matches!(
        api.playlist_suggestion("ps1", "").await,
        Err(Error::InvalidInput { .. })
    ));
}

async fn post(server: &MockServer, route: &str, body: Value, data: &Value, status: u16, key: &str) {
    Mock::given(method("POST"))
        .and(path(format!("/api/v1/playlist-suggestions/{route}")))
        .and(header("X-App-Locale", "ar"))
        .and(header("Idempotency-Key", key))
        .and(authenticated)
        .and(body_json(body))
        .respond_with(success(data, status))
        .expect(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn playlist_suggest_writes_match_the_contract() {
    let server = MockServer::start().await;
    let api = mock_client(&server);
    let data = fixtures();
    let key = aun_api::duplicates::new_duplicate_action_key().unwrap();
    let id = json!({ "id": "ps1" });

    post(
        &server,
        "ps1/dismiss",
        json!({"channelId":"ch1","revision":"rev1"}),
        &id,
        200,
        &key,
    )
    .await;
    assert_eq!(
        api.playlist_suggestion_dismiss("ps1", "ch1", "rev1", &key)
            .await
            .unwrap()
            .id,
        "ps1"
    );
    post(&server, "ps1/restore", json!({"channelId":"ch1"}), &id, 200, &key).await;
    api.playlist_suggestion_restore("ps1", "ch1", &key).await.unwrap();
    post(
        &server,
        "ps1/accept",
        json!({"channelId":"ch1","playlistId":"pl9"}),
        &id,
        200,
        &key,
    )
    .await;
    api.playlist_suggestion_accept("ps1", "ch1", "pl9", &key)
        .await
        .unwrap();
    post(
        &server,
        "scans",
        json!({"channelId":"ch1"}),
        &data["job"],
        202,
        &key,
    )
    .await;
    let job = api.playlist_suggest_scan("ch1", &key).await.unwrap();
    assert!(job.status.is_active());

    assert!(matches!(
        api.playlist_suggest_scan("ch1", "").await,
        Err(Error::InvalidInput { .. })
    ));
}

#[tokio::test]
async fn playlist_suggest_stale_revision_and_feature_off_surface_their_codes() {
    let server = MockServer::start().await;
    let api = mock_client(&server);
    Mock::given(method("POST"))
        .and(path("/api/v1/playlist-suggestions/ps1/dismiss"))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "success": false, "code": "stale_revision", "message": "تغيّر هذا الاقتراح، حدّث الصفحة.",
            "lang": "ar", "action": "refresh"
        })))
        .mount(&server)
        .await;
    let error = api
        .playlist_suggestion_dismiss("ps1", "ch1", "old", "k1")
        .await
        .unwrap_err();
    assert!(format!("{error:?}").contains("stale_revision"), "{error:?}");

    Mock::given(method("GET"))
        .and(path("/api/v1/playlist-suggestions"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "success": false, "code": "feature_off", "message": "Not available", "lang": "en",
            "action": "none", "feature": "playlistSuggestions"
        })))
        .mount(&server)
        .await;
    let error = api
        .playlist_suggestions(&PlaylistSuggestionsQuery {
            channel_id: "ch1".into(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(format!("{error:?}").contains("feature_off"), "{error:?}");
}

#[tokio::test]
async fn playlist_suggest_poll_job_follows_until_settled() {
    let server = MockServer::start().await;
    let api = mock_client(&server);
    let data = fixtures();
    let mut done = data["job"].clone();
    done["status"] = json!("succeeded");
    done["finishedAt"] = json!("2026-12-15T05:01:00.000Z");
    Mock::given(method("GET"))
        .and(path("/api/v1/playlist-suggestions/jobs/job1"))
        .and(query_param("channelId", "ch1"))
        .respond_with(success(&done, 200))
        .expect(1)
        .mount(&server)
        .await;
    let job: PlaylistSuggestJob = serde_json::from_value(data["job"].clone()).unwrap();
    let settled = api.playlist_suggest_poll_job(job, "ch1").await.unwrap();
    assert_eq!(settled.status, PlaylistSuggestJobStatus::Succeeded);

    // A settled job is answered without a request
    let failed: PlaylistSuggestJob = serde_json::from_value(data["failedJob"].clone()).unwrap();
    let same = api
        .playlist_suggest_poll_job(failed.clone(), "ch1")
        .await
        .unwrap();
    assert_eq!(same, failed);
}

#[tokio::test]
async fn playlist_suggestions_switch_and_create_with_videos() {
    let server = MockServer::start().await;
    let api = mock_client(&server);
    Mock::given(method("GET"))
        .and(path("/api/me/features"))
        .and(query_param("channelId", "ch1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true, "features": { "playlistSuggestions": true, "duplicates": false }
        })))
        .mount(&server)
        .await;
    assert!(api.playlist_suggestions_enabled(Some("ch1")).await.unwrap());

    Mock::given(method("POST"))
        .and(path("/api/playlists"))
        .and(header("channelId", "ch1"))
        .and(|req: &Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            body["videos"] == json!(["v1", "v2", "v3"]) && body["title"] == json!("Fiqh")
        })
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "success": true,
            "result": { "playlist": { "id": "pl9", "title": "Fiqh", "userId": "u1", "channelId": "ch1", "videos": ["v1", "v2", "v3"] } }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let created = api
        .playlist_create_with_videos(
            Some("ch1".into()),
            PlaylistMetadata {
                title: Some("Fiqh".into()),
                ..Default::default()
            },
            vec!["v1".into(), "v2".into(), "v3".into()],
        )
        .await;
    assert!(created.is_ok(), "{created:?}");
}
