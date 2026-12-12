#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use aun_api::client::AuthProvider;
use aun_api::duplicates::*;
use aun_api::{ApiClient, ApiConfig, Error, RequestSpec, RetryPolicy};
use reqwest::Method;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use wiremock::matchers::{body_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

fn fixtures() -> Value {
    serde_json::from_str(include_str!("fixtures/duplicates.json")).unwrap()
}

fn round_trip<T: DeserializeOwned + Serialize>(value: &Value) {
    let decoded: T = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(&serde_json::to_value(decoded).unwrap(), value);
}

#[test]
fn duplicate_contract_fixtures_round_trip() {
    let data = fixtures();
    round_trip::<Group>(&data["group"]);
    round_trip::<GroupsPage>(&data["groups"]);
    round_trip::<Job>(&data["job"]);
    round_trip::<TrashPage>(&data["trash"]);
    round_trip::<PlaylistGroupsPage>(&data["entries"]);
    round_trip::<BulkPreview>(&data["preview"]);
    round_trip::<DuplicateResolution>(&data["resolve"]);
    round_trip::<ApiErrorBody>(&data["error"]);
}

#[test]
fn duplicate_future_enum_values_are_tolerated() {
    let mut data = fixtures();
    data["group"]["confidence"] = json!("very_likely");
    data["group"]["signals"][0] = json!("audio_similarity");
    data["group"]["members"][0]["format"] = json!("live");
    data["group"]["members"][0]["visibility"] = json!("members");
    let group: Group = serde_json::from_value(data["group"].clone()).unwrap();
    assert_eq!(group.confidence, Confidence::Unknown);
    assert_eq!(group.signals[0], Signal::Unknown);
    assert_eq!(group.members[0].format, VideoFormat::Unknown);
    assert_eq!(group.members[0].visibility, DuplicateVisibility::Unknown);

    data["job"]["status"] = json!("future_status");
    data["job"]["kind"] = json!("future_kind");
    let job: Job = serde_json::from_value(data["job"].clone()).unwrap();
    assert_eq!(job.kind, JobKind::Unknown);
    assert_eq!(job.status, JobStatus::Unknown);
    assert!(!job.status.is_active());

    data["error"]["code"] = json!("future_code");
    data["error"]["action"] = json!("future_action");
    data["error"]["lang"] = json!("future_language");
    let error: ApiErrorBody = serde_json::from_value(data["error"].clone()).unwrap();
    assert_eq!(error.code, "future_code");
    assert_eq!(error.action, ApiErrorAction::Unknown);
    assert_eq!(error.lang, ApiErrorLanguage::Unknown);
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
    !req.headers.contains_key("channelid")
        && req
            .headers
            .get("authorization")
            .is_some_and(|value| value == "Bearer test")
}

fn success(data: &Value, status: u16) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(json!({ "success": true, "data": data }))
}

async fn post(server: &MockServer, route: &str, body: Value, data: &Value, status: u16, key: &str) {
    Mock::given(method("POST"))
        .and(path(format!("/api/v1/duplicates/{route}")))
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
async fn duplicate_posts_match_the_contract() {
    let server = MockServer::start().await;
    let api = mock_client(&server);
    let data = fixtures();
    let key = new_duplicate_action_key().unwrap();

    post(
        &server,
        "groups/g1/keep",
        json!({"revision":"r","keeperId":null}),
        &data["group"],
        200,
        &key,
    )
    .await;
    api.duplicate_keep("g1", "r", None, &key).await.unwrap();
    post(
        &server,
        "groups/g1/dismiss",
        json!({"revision":"r"}),
        &json!({"groupId":"g1"}),
        200,
        &key,
    )
    .await;
    api.duplicate_dismiss("g1", "r", &key).await.unwrap();
    post(
        &server,
        "groups/g1/remove",
        json!({"revision":"r","keeperId":"v1","removeIds":["v2"]}),
        &data["job"],
        202,
        &key,
    )
    .await;
    api.duplicate_remove("g1", "r", "v1", &["v2".into()], &key)
        .await
        .unwrap();

    post(&server, "bulk/preview", json!({}), &data["preview"], 200, &key).await;
    assert!(
        api.duplicate_bulk_preview(None, &key)
            .await
            .unwrap()
            .preview_id
            .is_none()
    );
    post(
        &server,
        "bulk/remove",
        json!({"previewId":"pv"}),
        &data["job"],
        202,
        &key,
    )
    .await;
    api.duplicate_bulk_remove("pv", &key).await.unwrap();
    post(
        &server,
        "scans",
        json!({"channelId":"c1"}),
        &data["job"],
        202,
        &key,
    )
    .await;
    api.duplicate_scan(Some("c1"), &key).await.unwrap();
    post(&server, "trash/v2/restore", json!({}), &data["job"], 202, &key).await;
    api.duplicate_restore("v2", &key).await.unwrap();
    post(
        &server,
        "playlists/watch_later/me/remove",
        json!({"revision":"r","groups":[{"videoId":"v1","keeperEntryId":"e1","removeEntryIds":["e2"]}]}),
        &data["job"],
        202,
        &key,
    )
    .await;
    api.duplicate_playlist_remove(
        CollectionType::WatchLater,
        "me",
        "r",
        &[PlaylistRemoval {
            video_id: "v1".into(),
            keeper_entry_id: "e1".into(),
            remove_entry_ids: vec!["e2".into()],
        }],
        &key,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn duplicate_reads_send_paging_locale_and_only_explicit_channel_scope() {
    let server = MockServer::start().await;
    let api = mock_client(&server);
    let data = fixtures();

    Mock::given(method("GET"))
        .and(path("/api/v1/duplicates/groups"))
        .and(header("X-App-Locale", "ar"))
        .and(authenticated)
        .and(query_param("channelId", "c1"))
        .and(query_param("confidence", "exact"))
        .and(query_param("cursor", "opaque/+="))
        .and(query_param("limit", "25"))
        .respond_with(success(&data["groups"], 200))
        .expect(1)
        .mount(&server)
        .await;
    let groups = api
        .duplicate_groups(&DuplicateGroupsQuery {
            channel_id: Some("c1".into()),
            confidence: Some(Confidence::Exact),
            cursor: Some("opaque/+=".into()),
            limit: Some(25),
        })
        .await
        .unwrap();
    assert_eq!(groups.next_cursor.as_deref(), Some("next/+="));

    Mock::given(method("GET"))
        .and(path("/api/v1/duplicates/groups/g1"))
        .and(header("X-App-Locale", "ar"))
        .and(authenticated)
        .respond_with(success(&data["group"], 200))
        .expect(2)
        .mount(&server)
        .await;
    assert_eq!(api.duplicate_group("g1").await.unwrap().id, "g1");
    let mut raw = RequestSpec::new(Method::GET, "/api/v1/duplicates/groups/g1".into(), "raw");
    raw.headers.push(("ChannelId".into(), "old-channel".into()));
    raw.headers.push(("X-App-Locale".into(), "en".into()));
    api.execute(raw).await.unwrap();

    for (route, fixture) in [("trash", "trash"), ("playlists/personal/p1/entries", "entries")] {
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/duplicates/{route}")))
            .and(header("X-App-Locale", "ar"))
            .and(authenticated)
            .and(query_param("cursor", "opaque/+="))
            .and(query_param("limit", "100"))
            .respond_with(success(&data[fixture], 200))
            .expect(1)
            .mount(&server)
            .await;
    }
    let page = DuplicatePageQuery {
        cursor: Some("opaque/+=".into()),
        limit: Some(100),
    };
    api.duplicate_trash(None, &page).await.unwrap();
    api.duplicate_playlist_entries(CollectionType::Personal, "p1", &page)
        .await
        .unwrap();

    Mock::given(method("GET"))
        .and(path("/api/v1/duplicates/resolve/v2"))
        .and(header("X-App-Locale", "ar"))
        .and(|req: &Request| {
            !req.headers.contains_key("authorization") && !req.headers.contains_key("channelid")
        })
        .respond_with(success(&data["resolve"], 200))
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(
        api.duplicate_resolve("v2").await.unwrap().format,
        VideoFormat::Short
    );

    Mock::given(method("GET"))
        .and(path("/api/me/features"))
        .and(header("X-App-Locale", "ar"))
        .and(authenticated)
        .and(query_param("channelId", "c1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true, "result": {"features":{"duplicates": true, "studioDuplicates": false}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(
        api.duplicate_features(Some("c1")).await.unwrap(),
        DuplicateFeatures {
            duplicates: true,
            studio_duplicates: false,
        }
    );
}

#[tokio::test]
async fn duplicate_action_key_survives_transport_and_user_retry() {
    let server = MockServer::start().await;
    let api = mock_client(&server);
    let data = fixtures();
    let unavailable = ResponseTemplate::new(503).set_body_json(json!({
        "success": false, "code": "service_unavailable", "message": "Try again.", "lang": "en", "action": "retry"
    }));
    let conflict = ResponseTemplate::new(409).set_body_json(&data["error"]);
    let done = success(&data["job"], 202);
    let seen = AtomicUsize::new(0);
    let key = new_duplicate_action_key().unwrap();
    assert_ne!(key, new_duplicate_action_key().unwrap());
    Mock::given(method("POST"))
        .and(path("/api/v1/duplicates/scans"))
        .and(header("Idempotency-Key", key.as_str()))
        .and(body_json(json!({})))
        .respond_with(move |_: &Request| match seen.fetch_add(1, Ordering::SeqCst) {
            0 => unavailable.clone(),
            1 => conflict.clone(),
            _ => done.clone(),
        })
        .expect(3)
        .mount(&server)
        .await;
    let Err(Error::Api { status: 409, body }) = api.duplicate_scan(None, &key).await else {
        panic!("expected structured job conflict");
    };
    assert_eq!(body.code, "job_in_progress");
    assert_eq!(body.job_id.as_deref(), Some("j1"));
    assert_eq!(body.message, data["error"]["message"]);
    assert_eq!(api.duplicate_scan(None, &key).await.unwrap().id, "j1");
}

#[tokio::test]
async fn duplicate_job_poller_backs_off_and_stops_on_terminal_status() {
    let server = MockServer::start().await;
    let api = mock_client(&server);
    let job = fixtures()["job"].clone();
    let mut running = job.clone();
    running["status"] = json!("running");
    let mut finished = job.clone();
    finished["status"] = json!("cancelled");
    let seen = AtomicUsize::new(0);
    Mock::given(method("GET"))
        .and(path("/api/v1/duplicates/jobs/j1"))
        .and(header("X-App-Locale", "ar"))
        .and(authenticated)
        .respond_with(move |_: &Request| {
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                success(&running, 200)
            } else {
                success(&finished, 200)
            }
        })
        .expect(2)
        .mount(&server)
        .await;
    let start = tokio::time::Instant::now();
    let job = api
        .duplicate_poll_job(serde_json::from_value(job).unwrap())
        .await
        .unwrap();
    assert_eq!(job.status, JobStatus::Cancelled);
    assert!(start.elapsed() >= Duration::from_secs(6));
    assert_eq!(api.duplicate_poll_job(job.clone()).await.unwrap(), job);
}
