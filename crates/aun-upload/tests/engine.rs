//! Upload engine tests against an in-process mock of api-videos + its TUS proxy.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aun_api::{ApiClient, ApiConfig, RetryPolicy};
use aun_common::Error;
use aun_common::platform::{Connectivity, NetworkState, SystemClock};
use aun_upload::{UploadConfig, UploadEngine, UploadListener, UploadRequest, UploadState};
use serde_json::json;
use wiremock::matchers::{header, header_exists, method, path, path_regex};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const KIB: usize = 1024;

fn api(server: &MockServer) -> ApiClient {
    api_with_token(server, Arc::new(StaticToken::default()))
}

fn api_with_token(server: &MockServer, token: Arc<StaticToken>) -> ApiClient {
    let mut c = ApiConfig::new(server.uri());
    c.retry = RetryPolicy {
        max_attempts: 1,
        base_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(5),
    };
    ApiClient::new(c).unwrap().with_auth(token)
}

#[derive(Default)]
struct StaticToken(AtomicUsize);
#[async_trait::async_trait]
impl aun_api::AuthProvider for StaticToken {
    async fn access_token(&self) -> Option<String> {
        Some("tok".into())
    }
    async fn refresh(&self) -> aun_common::Result<Option<String>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Some("tok".into()))
    }
}

fn cfg() -> UploadConfig {
    UploadConfig {
        chunk_size: Some(256 * KIB as u64),
        retry_base: Duration::from_millis(10),
        ..Default::default()
    }
}

fn video(dir: &std::path::Path, name: &str, len: usize) -> String {
    let p = dir.join(name);
    std::fs::write(&p, (0..len).map(|i| (i % 251) as u8).collect::<Vec<_>>()).unwrap();
    p.to_string_lossy().into_owned()
}

fn request(file: &str) -> UploadRequest {
    UploadRequest {
        file_path: file.into(),
        title: "درس".into(),
        description: None,
        mime_type: "video/mp4".into(),
        channel_id: Some("ch1".into()),
        is_public: Some(true),
        visibility: None,
        is_draft: false,
        reupload_video_id: None,
        file_name: None,
        reupload_file_name: None,
        tags: None,
        category: None,
        title_localized: Default::default(),
        description_localized: Default::default(),
        priority: 0,
    }
}

/// A TUS server that tracks the received offset and checks PATCHes arrive in order.
#[derive(Default)]
struct TusState {
    offset: AtomicU64,
    bytes: Mutex<Vec<u8>>,
    patches: AtomicUsize,
}

struct Patch(Arc<TusState>);
impl Respond for Patch {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let off: u64 = req
            .headers
            .get("Upload-Offset")
            .unwrap()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        if off != self.0.offset.load(Ordering::SeqCst) {
            return ResponseTemplate::new(409);
        }
        self.0.patches.fetch_add(1, Ordering::SeqCst);
        self.0.bytes.lock().unwrap().extend_from_slice(&req.body);
        let new = off + req.body.len() as u64;
        self.0.offset.store(new, Ordering::SeqCst);
        ResponseTemplate::new(204).insert_header("Upload-Offset", new.to_string().as_str())
    }
}

struct Head(Arc<TusState>);
impl Respond for Head {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        ResponseTemplate::new(200).insert_header(
            "Upload-Offset",
            self.0.offset.load(Ordering::SeqCst).to_string().as_str(),
        )
    }
}

async fn mount_api(server: &MockServer, initiate_expect: u64) {
    Mock::given(method("POST"))
        .and(path("/api/videos/upload/initiate"))
        .and(header("channelId", "ch1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true,
            "result": {"videoId": "v1", "tusSessionId": "s1", "chunkSize": 1, "minChunkSize": 256 * KIB}
        })))
        .expect(initiate_expect)
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/videos/upload/complete"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true, "result": {"videoId": "v1", "status": "processing", "message": "ok"}
        })))
        .mount(server)
        .await;
}

async fn single_initiate_body(server: &MockServer) -> serde_json::Value {
    let req = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .find(|req| req.url.path() == "/api/videos/upload/initiate")
        .unwrap();
    serde_json::from_slice(&req.body).unwrap()
}

async fn mount_proxy(server: &MockServer, tus: Arc<TusState>) {
    Mock::given(method("POST"))
        .and(path("/api/videos/tus"))
        .and(header("Tus-Resumable", "1.0.0"))
        .and(header_exists("Upload-Metadata"))
        .respond_with(ResponseTemplate::new(201).insert_header("Location", "/api/videos/tus/s1"))
        .mount(server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/api/videos/tus/s1"))
        .and(header("Authorization", "Bearer tok"))
        .and(header("Content-Type", "application/offset+octet-stream"))
        .respond_with(Patch(tus.clone()))
        .mount(server)
        .await;
    Mock::given(method("HEAD"))
        .and(path("/api/videos/tus/s1"))
        .respond_with(Head(tus))
        .mount(server)
        .await;
}

async fn wait_for(engine: &UploadEngine, id: &str, want: UploadState) -> aun_upload::UploadManifest {
    for _ in 0..400 {
        let m = engine.get(id).unwrap().unwrap();
        if m.state == want {
            return m;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("upload never reached {want:?}: {:?}", engine.get(id).unwrap());
}

#[derive(Default)]
struct Events {
    progress: Mutex<Vec<(u64, u64)>>,
    states: Mutex<Vec<UploadState>>,
}
impl UploadListener for Events {
    fn on_progress(&self, _: &str, sent: u64, total: u64) {
        self.progress.lock().unwrap().push((sent, total));
    }
    fn on_state(&self, _: &str, state: UploadState, _: Option<&Error>) {
        self.states.lock().unwrap().push(state);
    }
}

#[tokio::test]
async fn initiate_failure_code_survives_restart_and_is_recorded_again_after_retry() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/videos/upload/initiate"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "success": false, "code": "terms_required", "error": "Accept the current Terms"
        })))
        .expect(2)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "clip.mp4", KIB);
    let store = dir.path().join("q");
    let engine = UploadEngine::open(api(&server), &store, "u1", cfg()).unwrap();
    let id = engine.enqueue(request(&file)).unwrap();
    engine.start();

    let first = wait_for(&engine, &id, UploadState::Failed).await;
    assert_eq!(
        first.last_error.as_deref(),
        Some("forbidden: Accept the current Terms")
    );
    assert_eq!(first.last_error_kind.as_deref(), Some("forbidden"));
    assert_eq!(first.last_error_code.as_deref(), Some("terms_required"));
    engine.shutdown();

    let restarted = UploadEngine::open(api(&server), &store, "u1", cfg()).unwrap();
    assert_eq!(restarted.get(&id).unwrap(), Some(first.clone()));
    restarted.retry(&id).unwrap();
    let queued = restarted.get(&id).unwrap().unwrap();
    assert_eq!(queued.state, UploadState::Queued);
    assert_eq!(queued.last_error, None);
    assert_eq!(queued.last_error_kind, None);
    assert_eq!(queued.last_error_code, None);
    assert_eq!(
        aun_upload::ManifestStore::open(&store)
            .unwrap()
            .load_all()
            .unwrap(),
        vec![queued]
    );

    restarted.start();
    let second = wait_for(&restarted, &id, UploadState::Failed).await;
    assert_eq!(second.last_error, first.last_error);
    assert_eq!(second.last_error_kind, first.last_error_kind);
    assert_eq!(second.last_error_code, first.last_error_code);
    restarted.shutdown();
}

#[tokio::test]
async fn uploads_in_chunks_and_completes() {
    let server = MockServer::start().await;
    let tus = Arc::new(TusState::default());
    mount_api(&server, 1).await;
    mount_proxy(&server, tus.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "درس.mp4", 600 * KIB);

    let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", cfg()).unwrap();
    let events = Arc::new(Events::default());
    engine.add_listener(events.clone());
    let id = engine.enqueue(request(&file)).unwrap();
    engine.start();
    let m = wait_for(&engine, &id, UploadState::Done).await;

    assert_eq!(tus.patches.load(Ordering::SeqCst), 3); // 256 + 256 + 88 KiB
    assert_eq!(*tus.bytes.lock().unwrap(), std::fs::read(&file).unwrap());
    assert_eq!(m.video_id.as_deref(), Some("v1"));
    assert_eq!(m.offset, 600 * KIB as u64);
    assert_eq!(m.sha256.as_ref().map(String::len), Some(64));
    let initiate = single_initiate_body(&server).await;
    assert_eq!(
        initiate["fingerprint"],
        json!({
            "name": "درس.mp4", "size": m.file_size, "lastModified": m.file_mtime_ms,
            "hash": m.sha256.as_deref().unwrap(),
        })
    );
    assert_eq!(
        engine
            .find_by_checksum(m.sha256.as_deref().unwrap())
            .unwrap()
            .len(),
        1
    );
    let progress = events.progress.lock().unwrap().clone();
    assert_eq!(progress.last(), Some(&(600 * KIB as u64, 600 * KIB as u64)));
    assert!(
        progress.windows(2).all(|w| w[0].0 <= w[1].0),
        "progress went backwards"
    );
    let states = events.states.lock().unwrap().clone();
    for s in [
        UploadState::Hashing,
        UploadState::Initiating,
        UploadState::Uploading,
        UploadState::Completing,
        UploadState::Done,
    ] {
        assert!(states.contains(&s), "{s:?} missing from {states:?}");
    }

    // The create request carried the session metadata the proxy needs.
    let reqs = server.received_requests().await.unwrap();
    let initiate = reqs
        .iter()
        .find(|r| r.url.path() == "/api/videos/upload/initiate")
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&initiate.body).unwrap();
    assert_eq!(body["isPublic"], true);
    assert!(body.get("visibility").is_none());
    assert!(body.get("isDraft").is_none());
    let create = reqs
        .iter()
        .find(|r| r.method.as_str() == "POST" && r.url.path() == "/api/videos/tus")
        .unwrap();
    let meta = create.headers.get("Upload-Metadata").unwrap().to_str().unwrap();
    assert!(meta.contains("tusSessionId czE="), "{meta}");
    assert!(meta.contains("videoId djE="), "{meta}");
    let complete = reqs
        .iter()
        .find(|r| r.url.path() == "/api/videos/upload/complete")
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&complete.body).unwrap();
    assert_eq!(body["videoId"], "v1");
    assert_eq!(body["fileSize"], 600.0 * KIB as f64);

    engine.remove(&id).unwrap();
    assert!(engine.list().unwrap().is_empty());
    engine.shutdown();
}

#[tokio::test]
async fn resumes_after_restart_without_new_session() {
    let server = MockServer::start().await;
    let tus = Arc::new(TusState::default());
    mount_api(&server, 1).await; // one session in total, across both "app launches"
    mount_proxy(&server, tus.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", 700 * KIB);
    let store = dir.path().join("q");

    // First launch (throttled so it can't finish): quit after the first chunk lands.
    let id = {
        let mut slow = cfg();
        slow.bandwidth_bytes_per_sec = Some(400 * KIB as u64);
        let engine = UploadEngine::open(api(&server), &store, "u1", slow).unwrap();
        let mut request = request(&file);
        request.visibility = Some(aun_api::Visibility::Unlisted);
        request.is_draft = true;
        let id = engine.enqueue(request).unwrap();
        engine.start();
        for _ in 0..400 {
            if tus.patches.load(Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        engine.shutdown();
        tokio::time::sleep(Duration::from_millis(100)).await;
        id
    };
    let sent_before = tus.offset.load(Ordering::SeqCst);
    assert!(sent_before > 0 && sent_before < 700 * KIB as u64);

    // Second launch: re-queued, resyncs with HEAD and sends only the rest.
    let engine = UploadEngine::open(api(&server), &store, "u1", cfg()).unwrap();
    assert_eq!(engine.get(&id).unwrap().unwrap().state, UploadState::Queued);
    engine.start();
    wait_for(&engine, &id, UploadState::Done).await;
    assert_eq!(*tus.bytes.lock().unwrap(), std::fs::read(&file).unwrap());
    let requests = server.received_requests().await.unwrap();
    assert!(requests.iter().any(|request| request.method.as_str() == "HEAD"));
    let initiate = requests
        .iter()
        .find(|r| r.url.path() == "/api/videos/upload/initiate")
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&initiate.body).unwrap();
    assert_eq!(body["visibility"], "unlisted");
    assert!(body.get("isPublic").is_none());
    // Saved as a draft, and still one after the restart
    assert_eq!(body["isDraft"], true);
    engine.shutdown();
}

#[tokio::test]
async fn other_accounts_uploads_are_not_loaded() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", KIB);
    let store = dir.path().join("q");
    let e1 = UploadEngine::open(api(&server), &store, "u1", cfg()).unwrap();
    e1.enqueue(request(&file)).unwrap();
    let e2 = UploadEngine::open(api(&server), &store, "u2", cfg()).unwrap();
    assert!(e2.list().unwrap().is_empty());
    // A second engine for u1 on the same directory is refused while the first is open.
    assert!(matches!(
        UploadEngine::open(api(&server), &store, "u1", cfg()),
        Err(Error::Conflict { .. })
    ));
    drop(e1);
    assert_eq!(
        UploadEngine::open(api(&server), &store, "u1", cfg())
            .unwrap()
            .list()
            .unwrap()
            .len(),
        1
    );
    assert!(UploadEngine::open(api(&server).with_account("u3"), &store, "u1", cfg()).is_err());
}

/// Creates an upload only for metadata naming `session` (base64 in `Upload-Metadata`).
struct CreateFor {
    session: &'static str,
    location: &'static str,
}
impl Respond for CreateFor {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        use base64::Engine;
        let want = base64::engine::general_purpose::STANDARD.encode(self.session);
        let meta = req
            .headers
            .get("Upload-Metadata")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        if meta
            .split(',')
            .any(|kv| kv.trim() == format!("tusSessionId {want}"))
        {
            ResponseTemplate::new(201).insert_header("Location", self.location)
        } else {
            ResponseTemplate::new(404)
        }
    }
}

#[tokio::test]
async fn expired_proxy_session_starts_again_with_a_fresh_session() {
    let server = MockServer::start().await;
    let tus = Arc::new(TusState::default());
    mount_api(&server, 1).await;
    // The proxy forgot session s1: only the fresh session s2 may create the upload.
    Mock::given(method("POST"))
        .and(path("/api/videos/tus"))
        .respond_with(CreateFor {
            session: "s2",
            location: "/api/videos/tus/s2.v1",
        })
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/videos/upload/resume/v1"))
        .and(header("channelId", "ch1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true,
            "result": {"videoId": "v1", "tusSessionId": "s2", "expiresAt": "2099-01-01T00:00:00Z",
                       "chunkSize": 1, "minChunkSize": 256 * KIB, "resumable": true,
                       "videoMetadata": {"title": "t", "uploadStatus": "uploading"}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/api/videos/tus/s2.v1"))
        .and(header("Authorization", "Bearer tok"))
        .respond_with(Patch(tus.clone()))
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", 300 * KIB);
    let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", cfg()).unwrap();
    let id = engine.enqueue(request(&file)).unwrap();
    engine.start();
    let m = wait_for(&engine, &id, UploadState::Done).await;
    assert!(matches!(m.target, Some(aun_upload::TusTarget::Proxy { .. })));
    assert_eq!(m.tus_session_id.as_deref(), Some("s2"));
    assert_eq!(*tus.bytes.lock().unwrap(), std::fs::read(&file).unwrap());
    engine.shutdown();
}

#[tokio::test]
async fn upload_whose_session_ended_goes_on_with_a_new_one() {
    let server = MockServer::start().await;
    let tus = Arc::new(TusState::default());
    mount_api(&server, 1).await;
    Mock::given(method("POST"))
        .and(path("/api/videos/tus"))
        .respond_with(ResponseTemplate::new(201).insert_header("Location", "/api/videos/tus/s9.v1"))
        .expect(1)
        .mount(&server)
        .await;
    // Its session ended (404); with a new one the server still has it.
    Mock::given(path("/api/videos/tus/s9.v1"))
        .respond_with(ResponseTemplate::new(404))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    let size = 300 * KIB;
    Mock::given(method("GET"))
        .and(path("/api/videos/upload/resume/v1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true,
            "result": {"videoId": "v1", "tusSessionId": "s9", "tusUploadId": "s9.v1",
                       "tusUploadFileSize": size, "expiresAt": "2099-01-01T00:00:00Z",
                       "chunkSize": 1, "minChunkSize": 256 * KIB, "resumable": true,
                       "videoMetadata": {"title": "t", "uploadStatus": "uploading"}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("HEAD"))
        .and(path("/api/videos/tus/s9.v1"))
        .and(header("Authorization", "Bearer tok"))
        .respond_with(Head(tus.clone()))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/api/videos/tus/s9.v1"))
        .respond_with(Patch(tus.clone()))
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", size);
    let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", cfg()).unwrap();
    let id = engine.enqueue(request(&file)).unwrap();
    engine.start();
    let m = wait_for(&engine, &id, UploadState::Done).await;
    assert!(m.upload_url.unwrap().ends_with("/api/videos/tus/s9.v1"));
    assert_eq!(*tus.bytes.lock().unwrap(), std::fs::read(&file).unwrap());
    engine.shutdown();
}

#[tokio::test]
async fn rate_limited_initiate_backs_off_instead_of_hammering() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/videos/upload/initiate"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "120"))
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", KIB);
    let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", cfg()).unwrap();
    let id = engine.enqueue(request(&file)).unwrap();
    engine.start();
    for _ in 0..200 {
        if engine.get(&id).unwrap().unwrap().last_error.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(700)).await; // a scheduler tick passes
    let m = engine.get(&id).unwrap().unwrap();
    assert_eq!(m.state, UploadState::Waiting);
    assert_eq!(m.waiting_for, Some(aun_upload::WaitingFor::Server));
    assert_eq!(m.attempts, 0, "rate limiting is not a failure");
    let wait = m.not_before_ms - SystemClockNow::now();
    assert!(wait > 100_000, "should wait out Retry-After, waits {wait} ms");
    engine.shutdown();
}

/// A video host that answers 201 to every create and then 404 to the first `lost` uploads.
/// Upload n lives at `/api/videos/tus/up{n}`; `upload/resume` names the newest one.
#[derive(Default)]
struct LossyHost {
    lost: usize,
    /// PATCHes a lost upload accepts before it is gone.
    accepts: usize,
    creates: AtomicUsize,
    patches: AtomicUsize,
    resumes: AtomicUsize,
    tus: Arc<TusState>,
}

struct Lossy(Arc<LossyHost>);
impl Respond for Lossy {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let host = &self.0;
        let path = req.url.path();
        if path.starts_with("/api/videos/upload/resume/") {
            host.resumes.fetch_add(1, Ordering::SeqCst);
            let n = host.creates.load(Ordering::SeqCst);
            return ResponseTemplate::new(200).set_body_json(json!({
                "success": true,
                "result": {"videoId": "v1", "tusSessionId": "s2", "tusUploadId": format!("up{n}"),
                           "expiresAt": "2099-01-01T00:00:00Z", "chunkSize": 1, "minChunkSize": 256 * KIB, "resumable": true,
                           "videoMetadata": {"title": "t", "uploadStatus": "uploading"}}
            }));
        }
        if req.method.as_str() == "POST" {
            let n = host.creates.fetch_add(1, Ordering::SeqCst) + 1;
            host.patches.store(0, Ordering::SeqCst);
            host.tus.offset.store(0, Ordering::SeqCst);
            host.tus.bytes.lock().unwrap().clear();
            return ResponseTemplate::new(201)
                .insert_header("Location", format!("/api/videos/tus/up{n}").as_str());
        }
        let n: usize = path.rsplit("up").next().unwrap().parse().unwrap();
        let patched = host.patches.load(Ordering::SeqCst);
        if req.method.as_str() != "PATCH" || (n <= host.lost && patched >= host.accepts) {
            return ResponseTemplate::new(404);
        }
        host.patches.fetch_add(1, Ordering::SeqCst);
        Patch(host.tus.clone()).respond(req)
    }
}

async fn mount_lossy(server: &MockServer, lost: usize, accepts: usize) -> Arc<LossyHost> {
    let host = Arc::new(LossyHost {
        lost,
        accepts,
        ..Default::default()
    });
    mount_api(server, 1).await;
    Mock::given(path_regex("^/api/videos/(tus|upload/resume/)"))
        .respond_with(Lossy(host.clone()))
        .mount(server)
        .await;
    host
}

async fn wait_for_resumes(host: &LossyHost, want: usize) {
    for _ in 0..400 {
        if host.resumes.load(Ordering::SeqCst) >= want {
            tokio::time::sleep(Duration::from_millis(100)).await; // the engine is in its wait now
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("upload/resume was not asked {want} times");
}

/// Waits of 30 s and more, so a test that gets past one did not sit it out.
fn long_waits() -> UploadConfig {
    UploadConfig {
        retry_base: Duration::from_secs(60),
        ..cfg()
    }
}

#[tokio::test]
async fn two_lost_uploads_in_a_row_then_success() {
    let server = MockServer::start().await;
    let host = mount_lossy(&server, 2, 0).await;
    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", 300 * KIB);
    let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", cfg()).unwrap();
    let id = engine.enqueue(request(&file)).unwrap();
    engine.start();
    let m = wait_for(&engine, &id, UploadState::Done).await;
    assert_eq!(host.creates.load(Ordering::SeqCst), 3);
    assert_eq!(m.attempts, 0);
    assert_eq!(m.last_error, None);
    assert_eq!(*host.tus.bytes.lock().unwrap(), std::fs::read(&file).unwrap());
    engine.shutdown();
}

#[tokio::test]
async fn always_lost_upload_fails_after_the_last_try() {
    let server = MockServer::start().await;
    let host = mount_lossy(&server, usize::MAX, 0).await;
    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", 300 * KIB);
    let mut c = cfg();
    c.retry_base = Duration::from_millis(40);
    let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", c).unwrap();
    let id = engine.enqueue(request(&file)).unwrap();
    let started = std::time::Instant::now();
    engine.start();
    let m = wait_for(&engine, &id, UploadState::Failed).await;
    assert!(
        started.elapsed() >= Duration::from_millis(20 + 60 + 160),
        "waits grow"
    );
    tokio::time::sleep(Duration::from_millis(700)).await; // a scheduler tick passes
    assert_eq!(host.creates.load(Ordering::SeqCst), 5); // the first and 4 recoveries
    assert_eq!(host.resumes.load(Ordering::SeqCst), 4);
    assert_eq!(
        m.last_error.as_deref(),
        Some("not found: TUS PATCH: 404 Not Found")
    );
    assert_eq!(m.last_error_kind.as_deref(), Some("not_found"));
    engine.shutdown();
}

#[tokio::test]
async fn pause_and_cancel_stop_the_wait_after_a_lost_upload() {
    let server = MockServer::start().await;
    let host = mount_lossy(&server, 2, 0).await;
    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", 300 * KIB);
    let store = dir.path().join("q");
    let engine = UploadEngine::open(api(&server), &store, "u1", long_waits()).unwrap();
    let id = engine.enqueue(request(&file)).unwrap();
    engine.start();
    wait_for_resumes(&host, 2).await; // the first recovery is immediate, the second waits
    engine.pause(&id).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(engine.get(&id).unwrap().unwrap().state, UploadState::Paused);
    assert_eq!(host.creates.load(Ordering::SeqCst), 2);

    // Resuming does not sit out the old wait: that run has ended.
    engine.resume(&id).unwrap();
    wait_for(&engine, &id, UploadState::Done).await;
    assert_eq!(host.creates.load(Ordering::SeqCst), 3);
    engine.shutdown();

    let server = MockServer::start().await;
    let host = mount_lossy(&server, usize::MAX, 0).await;
    let store = dir.path().join("q2");
    let engine = UploadEngine::open(api(&server), &store, "u1", long_waits()).unwrap();
    let id = engine.enqueue(request(&file)).unwrap();
    engine.start();
    wait_for_resumes(&host, 2).await;
    engine.cancel(&id).await.unwrap();
    engine.shutdown();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let m = engine.get(&id).unwrap().unwrap();
    assert_eq!(m.state, UploadState::Cancelled);
    assert_eq!(m.last_error, None);
    assert_eq!(host.creates.load(Ordering::SeqCst), 2);
    // The run ended with the cancel: it no longer holds the store.
    UploadEngine::open(api(&server), &store, "u1", cfg()).unwrap();
}

#[tokio::test]
async fn metered_network_stops_the_wait_after_a_lost_upload() {
    let server = MockServer::start().await;
    let host = mount_lossy(&server, 2, 0).await;
    let net = Arc::new(Net {
        metered: AtomicBool::new(false),
    });
    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", 300 * KIB);
    let mut c = long_waits();
    c.wifi_only = true;
    let engine = UploadEngine::open_with(
        api(&server),
        dir.path().join("q"),
        "u1",
        c,
        net.clone(),
        Arc::new(SystemClock),
    )
    .unwrap();
    let id = engine.enqueue(request(&file)).unwrap();
    engine.start();
    wait_for_resumes(&host, 2).await;
    net.metered.store(true, Ordering::SeqCst);
    wait_for(&engine, &id, UploadState::Waiting).await;
    assert_eq!(host.creates.load(Ordering::SeqCst), 2);
    net.metered.store(false, Ordering::SeqCst);
    engine.poke();
    wait_for(&engine, &id, UploadState::Done).await;
    engine.shutdown();
}

#[tokio::test]
async fn upload_lost_after_accepting_bytes_recovers_once_only() {
    let server = MockServer::start().await;
    let host = mount_lossy(&server, usize::MAX, 1).await;
    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", 600 * KIB);
    let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", cfg()).unwrap();
    let id = engine.enqueue(request(&file)).unwrap();
    engine.start();
    let m = wait_for(&engine, &id, UploadState::Failed).await;
    assert!(m.bytes_accepted);
    assert_eq!(host.creates.load(Ordering::SeqCst), 2);
    assert_eq!(host.resumes.load(Ordering::SeqCst), 1);
    assert_eq!(
        m.last_error.as_deref(),
        Some("not found: TUS PATCH: 404 Not Found")
    );
    engine.shutdown();
}

#[tokio::test]
async fn lost_upload_of_a_deleted_or_foreign_video_fails_at_once() {
    for (status, kind) in [(404, "not_found"), (403, "forbidden")] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/videos/upload/resume/v1"))
            .respond_with(
                ResponseTemplate::new(status).set_body_json(json!({"success": false, "error": "refused"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let host = mount_lossy(&server, usize::MAX, 0).await;
        let dir = tempfile::tempdir().unwrap();
        let file = video(dir.path(), "a.mp4", 64 * KIB);
        let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", long_waits()).unwrap();
        let id = engine.enqueue(request(&file)).unwrap();
        engine.start();
        let m = wait_for(&engine, &id, UploadState::Failed).await;
        assert_eq!(m.last_error_kind.as_deref(), Some(kind));
        assert_eq!(host.creates.load(Ordering::SeqCst), 1);
        engine.shutdown();
    }
}

struct SystemClockNow;
impl SystemClockNow {
    fn now() -> i64 {
        use aun_common::platform::Clock;
        SystemClock.now_ms()
    }
}

struct Net {
    metered: AtomicBool,
}
impl Connectivity for Net {
    fn current(&self) -> NetworkState {
        NetworkState {
            online: true,
            metered: self.metered.load(Ordering::SeqCst),
        }
    }
}

#[tokio::test]
async fn wifi_only_waits_on_metered_network() {
    let server = MockServer::start().await;
    let tus = Arc::new(TusState::default());
    mount_api(&server, 1).await;
    mount_proxy(&server, tus.clone()).await;
    let net = Arc::new(Net {
        metered: AtomicBool::new(true),
    });
    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", 100 * KIB);
    let mut c = cfg();
    c.wifi_only = true;
    let engine = UploadEngine::open_with(
        api(&server),
        dir.path().join("q"),
        "u1",
        c,
        net.clone(),
        Arc::new(SystemClock),
    )
    .unwrap();
    let id = engine.enqueue(request(&file)).unwrap();
    engine.start();
    wait_for(&engine, &id, UploadState::Waiting).await;
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "nothing sent on cellular"
    );

    net.metered.store(false, Ordering::SeqCst);
    engine.poke();
    wait_for(&engine, &id, UploadState::Done).await;
    engine.shutdown();
}

#[tokio::test]
async fn cancel_terminates_and_changed_file_fails() {
    let server = MockServer::start().await;
    let tus = Arc::new(TusState::default());
    mount_api(&server, 1).await;
    mount_proxy(&server, tus.clone()).await;
    Mock::given(method("DELETE"))
        .and(path_regex("^/api/videos/tus/s1$"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", 2048 * KIB);
    let mut c = cfg();
    c.bandwidth_bytes_per_sec = Some(512 * KIB as u64); // slow enough to cancel mid-way
    let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", c).unwrap();
    let id = engine.enqueue(request(&file)).unwrap();
    engine.start();
    wait_for(&engine, &id, UploadState::Uploading).await;
    for _ in 0..200 {
        if engine.get(&id).unwrap().unwrap().upload_url.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    engine.cancel(&id).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(engine.get(&id).unwrap().unwrap().state, UploadState::Cancelled);
    assert!(engine.cancel(&id).await.is_ok());

    // A file that changes after queueing is not resumed.
    let file2 = video(dir.path(), "b.mp4", 10 * KIB);
    let id2 = engine.enqueue(request(&file2)).unwrap();
    engine.pause(&id2).unwrap();
    std::fs::write(&file2, b"different").unwrap();
    engine.resume(&id2).unwrap();
    let m = wait_for(&engine, &id2, UploadState::Failed).await;
    assert!(m.last_error.unwrap().contains("changed"));
    engine.shutdown();
}

#[tokio::test]
async fn rejects_bad_input() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", cfg()).unwrap();
    assert!(matches!(
        engine.enqueue(request("/nonexistent/x.mp4")),
        Err(Error::InvalidInput { .. })
    ));
    let empty = video(dir.path(), "e.mp4", 0);
    assert!(matches!(
        engine.enqueue(request(&empty)),
        Err(Error::InvalidInput { .. })
    ));
    let mut r = request(&video(dir.path(), "a.mp4", 10));
    r.title = " ".into();
    assert!(matches!(engine.enqueue(r), Err(Error::InvalidInput { .. })));
    assert!(UploadEngine::open(api(&server), dir.path().join("q"), "", cfg()).is_err());
}

#[tokio::test]
async fn foreign_upload_location_fails_without_sending_the_token() {
    let server = MockServer::start().await;
    mount_api(&server, 1).await;
    // A hostile proxy response pointing the upload (and our bearer token) at another origin.
    Mock::given(method("POST"))
        .and(path("/api/videos/tus"))
        .respond_with(ResponseTemplate::new(201).insert_header("Location", "https://evil.example/tus/s1"))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", 10 * KIB);
    let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", cfg()).unwrap();
    let id = engine.enqueue(request(&file)).unwrap();
    engine.start();
    let m = wait_for(&engine, &id, UploadState::Failed).await;
    assert_eq!(m.upload_url, None);
    let reqs = server.received_requests().await.unwrap();
    assert!(!reqs.iter().any(|r| r.method.as_str() == "PATCH"));
    engine.shutdown();
}

#[tokio::test]
async fn insecure_tus_endpoint_override_is_refused() {
    let server = MockServer::start().await;
    mount_api(&server, 1).await;
    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", 10 * KIB);
    let mut c = cfg();
    c.tus_endpoint = Some("http://uploads.example.com/api/videos/tus".into());
    let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", c).unwrap();
    let id = engine.enqueue(request(&file)).unwrap();
    engine.start();
    wait_for(&engine, &id, UploadState::Failed).await;
    engine.shutdown();
}

const SOURCE_ID: &str = "content://test/videos/42";

#[derive(Default)]
struct MemorySource {
    bytes: Vec<u8>,
    reads: Mutex<Vec<u64>>,
    changed: AtomicBool,
    fail_read: AtomicBool,
    premature_eof: AtomicBool,
    changed_after_patch: Option<Arc<TusState>>,
    size_calls: AtomicUsize,
    fingerprint_calls: AtomicUsize,
    late_read_error: Option<(Arc<TusState>, Error)>,
}

impl aun_upload::UploadSource for MemorySource {
    fn size(&self) -> aun_common::Result<u64> {
        self.size_calls.fetch_add(1, Ordering::SeqCst);
        let changed = self
            .changed_after_patch
            .as_ref()
            .is_some_and(|tus| tus.offset.load(Ordering::SeqCst) > 0);
        Ok(self.bytes.len() as u64 + u64::from(changed))
    }

    fn fingerprint(&self) -> aun_common::Result<String> {
        self.fingerprint_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.changed.load(Ordering::SeqCst).to_string())
    }

    fn read_at(&self, offset: u64, len: u64) -> aun_common::Result<Vec<u8>> {
        assert!(len <= 64 * KIB as u64);
        self.reads.lock().unwrap().push(offset);
        if offset >= 256 * KIB as u64
            && let Some((tus, error)) = &self.late_read_error
            && tus.offset.load(Ordering::SeqCst) > 0
        {
            return Err(error.clone());
        }
        if self.fail_read.load(Ordering::SeqCst) {
            return Err(Error::Platform("stream read failed".into()));
        }
        if self.premature_eof.load(Ordering::SeqCst) {
            return Ok(vec![]);
        }
        let start = offset as usize;
        let end = (start + (len as usize).min(11 * KIB)).min(self.bytes.len());
        Ok(self.bytes[start..end].to_vec())
    }
}

struct Opener(Option<Arc<MemorySource>>);
impl aun_upload::UploadSourceOpener for Opener {
    fn reopen(&self, id: String) -> aun_common::Result<Arc<dyn aun_upload::UploadSource>> {
        assert_eq!(id, SOURCE_ID);
        self.0
            .clone()
            .map(|source| source as Arc<dyn aun_upload::UploadSource>)
            .ok_or_else(|| Error::Platform("URI permission revoked".into()))
    }
}

#[tokio::test]
async fn stream_restart_resumes_at_saved_offset_without_staging() {
    use sha2::{Digest, Sha256};

    let server = MockServer::start().await;
    let tus = Arc::new(TusState::default());
    mount_api(&server, 1).await;
    mount_proxy(&server, tus.clone()).await;
    let store = tempfile::tempdir().unwrap();
    let source = Arc::new(MemorySource {
        bytes: (0..700 * KIB).map(|i| (i % 251) as u8).collect(),
        ..Default::default()
    });
    let mut slow = cfg();
    slow.bandwidth_bytes_per_sec = Some(256 * KIB as u64);
    let first = UploadEngine::open(api(&server), store.path(), "u1", slow).unwrap();
    first
        .register_source_opener(Arc::new(Opener(Some(source.clone()))))
        .unwrap();
    let id = first
        .enqueue_stream_with_last_modified(request("picked.mp4"), SOURCE_ID.into(), 1_700_000_000_123)
        .unwrap();
    first.start();

    let saved = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let offset = first.get(&id).unwrap().unwrap().offset;
            if offset > 0 {
                break offset;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(saved, 256 * KIB as u64);
    first.shutdown();
    drop(first);
    let second = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match UploadEngine::open(api(&server), store.path(), "u1", cfg()) {
                Ok(engine) => break engine,
                Err(Error::Conflict { .. }) => tokio::time::sleep(Duration::from_millis(5)).await,
                Err(e) => panic!("could not reopen queue: {e}"),
            }
        }
    })
    .await
    .unwrap();

    assert_eq!(second.get(&id).unwrap().unwrap().offset, saved);
    source.reads.lock().unwrap().clear();
    second
        .register_source_opener(Arc::new(Opener(Some(source.clone()))))
        .unwrap();
    second.start();
    let done = wait_for(&second, &id, UploadState::Done).await;
    assert_eq!(
        done.sha256.as_deref().unwrap(),
        Sha256::digest(&source.bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    let initiate = single_initiate_body(&server).await;
    assert_eq!(
        initiate["fingerprint"],
        json!({
            "name": "picked.mp4", "size": source.bytes.len(), "lastModified": 1_700_000_000_123_i64,
            "hash": done.sha256.as_deref().unwrap(),
        })
    );
    assert_eq!(source.reads.lock().unwrap().first(), Some(&saved));
    assert_eq!(*tus.bytes.lock().unwrap(), source.bytes);
    assert!(!store.path().join("picked.mp4").exists());
    second.shutdown();
}

#[tokio::test]
async fn stream_failures_surface_source_errors() {
    for (case, expected) in [
        ("missing opener", "opener missing"),
        ("revoked", "URI permission revoked"),
        ("read error", "stream read failed"),
        ("early EOF", "invalid read length"),
        ("fingerprint", "source changed"),
        ("size", "source changed"),
    ] {
        let server = MockServer::start().await;
        let tus = Arc::new(TusState::default());
        let transfer = matches!(case, "missing opener" | "size");
        mount_api(&server, u64::from(transfer)).await;
        mount_proxy(&server, tus.clone()).await;
        let store = tempfile::tempdir().unwrap();
        let mut config = cfg();
        config.compute_checksum = false;
        let source = Arc::new(MemorySource {
            bytes: vec![17; 600 * KIB],
            changed_after_patch: (case == "size").then(|| tus.clone()),
            ..Default::default()
        });
        let first = UploadEngine::open(api(&server), store.path(), "u1", config.clone()).unwrap();
        first
            .register_source_opener(Arc::new(Opener(Some(source.clone()))))
            .unwrap();
        let id = first
            .enqueue_stream(request("picked.mp4"), SOURCE_ID.into())
            .unwrap();
        if case == "fingerprint" {
            first.pause(&id).unwrap();
        }
        drop(first);
        source.changed.store(case == "fingerprint", Ordering::SeqCst);
        source.fail_read.store(case == "read error", Ordering::SeqCst);
        source.premature_eof.store(case == "early EOF", Ordering::SeqCst);

        let second = UploadEngine::open(api(&server), store.path(), "u1", config).unwrap();
        if case != "missing opener" {
            second
                .register_source_opener(Arc::new(Opener((case != "revoked").then(|| source.clone()))))
                .unwrap();
        }
        second.start();
        if case == "fingerprint" {
            assert_eq!(second.get(&id).unwrap().unwrap().state, UploadState::Paused);
            second.resume(&id).unwrap();
        }
        let failed = wait_for(&second, &id, UploadState::Failed).await;
        assert!(failed.last_error.unwrap().contains(expected), "{case}");
        assert_eq!(failed.offset, if case == "size" { 256 * KIB as u64 } else { 0 });
        if case == "missing opener" {
            second
                .register_source_opener(Arc::new(Opener(Some(source))))
                .unwrap();
            second.retry(&id).unwrap();
            wait_for(&second, &id, UploadState::Done).await;
        }
        second.shutdown();
    }
}

#[tokio::test]
async fn local_read_errors_do_not_trigger_tus_recovery() {
    for error in [
        Error::not_found("content URI disappeared".into()),
        Error::Forbidden {
            code: None,
            message: "URI permission revoked".into(),
        },
    ] {
        let server = MockServer::start().await;
        let tus = Arc::new(TusState::default());
        mount_api(&server, 1).await;
        mount_proxy(&server, tus.clone()).await;
        Mock::given(method("GET"))
            .and(path("/api/videos/upload/resume/v1"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let token = Arc::new(StaticToken::default());
        let dir = tempfile::tempdir().unwrap();
        let source = Arc::new(MemorySource {
            bytes: vec![17; 512 * KIB],
            late_read_error: Some((tus.clone(), error.clone())),
            ..Default::default()
        });
        let engine = UploadEngine::open(
            api_with_token(&server, token.clone()),
            dir.path(),
            "u1",
            UploadConfig {
                compute_checksum: false,
                ..cfg()
            },
        )
        .unwrap();
        engine
            .register_source_opener(Arc::new(Opener(Some(source))))
            .unwrap();
        let id = engine
            .enqueue_stream(request("picked.mp4"), SOURCE_ID.into())
            .unwrap();
        engine.start();
        let failed = wait_for(&engine, &id, UploadState::Failed).await;
        assert_eq!(failed.last_error.as_deref(), Some(error.to_string().as_str()));
        assert_eq!(failed.offset, 256 * KIB as u64);
        assert_eq!(token.0.load(Ordering::SeqCst), 0);
        assert_eq!(tus.patches.load(Ordering::SeqCst), 1);
        server.verify().await;
        engine.shutdown();
    }
}

#[tokio::test]
async fn stream_metadata_is_checked_at_chunk_boundaries() {
    for drift in [false, true] {
        let server = MockServer::start().await;
        let tus = Arc::new(TusState::default());
        mount_api(&server, 1).await;
        mount_proxy(&server, tus.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let source = Arc::new(MemorySource {
            bytes: vec![17; 512 * KIB],
            changed_after_patch: drift.then(|| tus.clone()),
            ..Default::default()
        });
        let engine = UploadEngine::open(api(&server), dir.path(), "u1", cfg()).unwrap();
        engine
            .register_source_opener(Arc::new(Opener(Some(source.clone()))))
            .unwrap();
        let id = engine
            .enqueue_stream(request("picked.mp4"), SOURCE_ID.into())
            .unwrap();
        engine.start();

        if drift {
            let failed = wait_for(&engine, &id, UploadState::Failed).await;
            assert!(failed.last_error.unwrap().contains("source changed"));
            assert_eq!(failed.offset, 256 * KIB as u64);
            assert_eq!(tus.patches.load(Ordering::SeqCst), 1);
            assert_eq!(source.size_calls.load(Ordering::SeqCst), 6);
            assert_eq!(source.fingerprint_calls.load(Ordering::SeqCst), 5);
        } else {
            wait_for(&engine, &id, UploadState::Done).await;
            assert_eq!(tus.patches.load(Ordering::SeqCst), 2);
            // Enqueue, open, post-checksum, post-fingerprint, twice per chunk, and pre-completion.
            assert_eq!(source.size_calls.load(Ordering::SeqCst), 9);
            assert_eq!(source.fingerprint_calls.load(Ordering::SeqCst), 9);
        }
        assert!(source.reads.lock().unwrap().len() > 16);
        engine.shutdown();
    }
}

#[tokio::test]
async fn reauthorise_rejects_traversal_in_tus_upload_id() {
    let server = MockServer::start().await;
    mount_api(&server, 1).await;
    // First TUS POST returns 404 so engine calls /upload/resume/{videoId}
    Mock::given(method("POST"))
        .and(path("/api/videos/tus"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    // Resume returns a path-traversal tusUploadId
    Mock::given(method("GET"))
        .and(path_regex("^/api/videos/upload/resume/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "success": true,
            "result": {
                "tusSessionId": "s2",
                "tusUploadId": "..",
                "chunkSize": 262144, "minChunkSize": 262144
            }
        })))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", 10 * KIB);
    let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", cfg()).unwrap();
    let id = engine.enqueue(request(&file)).unwrap();
    engine.start();
    let failed = wait_for(&engine, &id, UploadState::Failed).await;
    assert_eq!(failed.upload_url, None);
    let reqs = server.received_requests().await.unwrap();
    assert!(
        !reqs
            .iter()
            .any(|r| r.method.as_str() == "HEAD" || r.method.as_str() == "PATCH")
    );
    engine.shutdown();
}

/// `upload/resume/vF` for a re-upload into the failed video `vF`.
async fn mount_reupload_resume(server: &MockServer, result: serde_json::Value, expect: u64) {
    Mock::given(method("GET"))
        .and(path("/api/videos/upload/resume/vF"))
        .and(header("channelId", "ch1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"success": true, "result": result})))
        .expect(expect)
        .mount(server)
        .await;
}

fn reupload(file: &str) -> UploadRequest {
    UploadRequest {
        reupload_video_id: Some("vF".into()),
        ..request(file)
    }
}

#[tokio::test]
async fn reupload_goes_into_the_existing_video_without_initiate() {
    let server = MockServer::start().await;
    let tus = Arc::new(TusState::default());
    mount_api(&server, 0).await; // never a new video
    mount_proxy(&server, tus.clone()).await;
    mount_reupload_resume(
        &server,
        json!({"videoId": "vF", "tusSessionId": "s1", "expiresAt": "2099-01-01T00:00:00Z",
               "chunkSize": 1, "minChunkSize": 256 * KIB, "resumable": false,
               "videoMetadata": {"title": "t", "uploadStatus": "uploading"}}),
        1,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", 300 * KIB);
    let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", cfg()).unwrap();
    let events = Arc::new(Events::default());
    engine.add_listener(events.clone());
    let id = engine.enqueue(reupload(&file)).unwrap();
    let queued = engine.get(&id).unwrap().unwrap();
    assert_eq!(queued.video_id.as_deref(), Some("vF"));
    assert_eq!(queued.request.reupload_video_id.as_deref(), Some("vF"));
    engine.start();
    let m = wait_for(&engine, &id, UploadState::Done).await;

    assert_eq!(m.video_id.as_deref(), Some("vF"));
    assert_eq!(*tus.bytes.lock().unwrap(), std::fs::read(&file).unwrap());
    assert!(events.states.lock().unwrap().contains(&UploadState::Initiating));
    let reqs = server.received_requests().await.unwrap();
    let create = reqs
        .iter()
        .find(|r| r.method.as_str() == "POST" && r.url.path() == "/api/videos/tus")
        .unwrap();
    let meta = create.headers.get("Upload-Metadata").unwrap().to_str().unwrap();
    assert!(meta.contains("videoId dkY="), "{meta}");
    let complete = reqs
        .iter()
        .find(|r| r.url.path() == "/api/videos/upload/complete")
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&complete.body).unwrap();
    assert_eq!(body["videoId"], "vF");
    engine.shutdown();
}

/// The server names the earlier upload `old.vF` of `vF`, of `size` bytes, and has `bytes` of it. A new upload is `s1`.
async fn mount_earlier(server: &MockServer, size: usize, bytes: &[u8]) -> (Arc<TusState>, Arc<TusState>) {
    mount_earlier_of(server, size, bytes, json!({})).await
}

/// The same, with what the server says of the earlier upload's file: `tusUploadFileName`, `tusUploadFileHash`.
async fn mount_earlier_of(
    server: &MockServer,
    size: usize,
    bytes: &[u8],
    file: serde_json::Value,
) -> (Arc<TusState>, Arc<TusState>) {
    let (old, new) = (Arc::new(TusState::default()), Arc::new(TusState::default()));
    old.offset.store(bytes.len() as u64, Ordering::SeqCst);
    old.bytes.lock().unwrap().extend(bytes);
    mount_api(server, 0).await;
    mount_proxy(server, new.clone()).await;
    let mut result = json!({"videoId": "vF", "tusSessionId": "s9", "tusUploadId": "old.vF",
        "tusUploadFileSize": size, "expiresAt": "2099-01-01T00:00:00Z", "chunkSize": 1,
        "minChunkSize": 256 * KIB, "resumable": true,
        "videoMetadata": {"title": "t", "uploadStatus": "failed"}});
    for (key, value) in file.as_object().unwrap() {
        result[key] = value.clone();
    }
    Mock::given(method("GET"))
        .and(path("/api/videos/upload/resume/vF"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"success": true, "result": result})))
        .mount(server)
        .await;
    Mock::given(method("HEAD"))
        .and(path("/api/videos/tus/old.vF"))
        .respond_with(Head(old.clone()))
        .mount(server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/api/videos/tus/old.vF"))
        .respond_with(Patch(old.clone()))
        .mount(server)
        .await;
    (old, new)
}

/// Without its hash on this device, the earlier upload is known by size and original name. Any other file starts
/// from 0 in the same video, and not a byte of it goes into the earlier upload.
#[tokio::test]
async fn reupload_goes_on_only_in_an_upload_of_the_same_name_and_size() {
    let copy = Some("lesson.mp4"); // the app's copy has another name than the picked file
    for (picked, kept, goes_on) in [
        (None, Some("a.mp4"), true),
        (copy, Some("lesson.mp4"), true),
        (copy, Some("a.mp4"), false),
        (None, Some("other.mp4"), false),
        (None, Some(""), false),
        (None, None, false),
    ] {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let size = 300 * KIB;
        let file = video(dir.path(), "a.mp4", size);
        let content = std::fs::read(&file).unwrap();
        let theirs = if goes_on {
            content[..100 * KIB].to_vec()
        } else {
            vec![0xEE; 100 * KIB]
        };
        let (old, new) = mount_earlier(&server, size, &theirs).await;
        let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", cfg()).unwrap();
        let id = engine
            .enqueue(UploadRequest {
                file_name: picked.map(Into::into),
                reupload_file_name: kept.map(Into::into),
                ..reupload(&file)
            })
            .unwrap();
        engine.start();
        let m = wait_for(&engine, &id, UploadState::Done).await;
        let case = format!("{picked:?}, {kept:?}");
        assert_eq!(m.video_id.as_deref(), Some("vF"), "{case}");
        let (used, untouched) = if goes_on { (old, new) } else { (new, old) };
        assert!(
            *used.bytes.lock().unwrap() == content,
            "{case}: the file is not whole"
        );
        assert_eq!(untouched.patches.load(Ordering::SeqCst), 0, "{case}");
        engine.shutdown();
    }
}

/// This device sent the earlier upload and kept its hash, also over an app start: the content decides, whatever
/// the names are.
#[tokio::test]
async fn reupload_goes_on_only_with_the_content_this_device_sent_before() {
    for same in [true, false] {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let size = 300 * KIB;
        let file = video(dir.path(), "a.mp4", size);
        let content = std::fs::read(&file).unwrap();
        let (old, new) = mount_earlier(&server, size, &content[..100 * KIB]).await;
        let q = dir.path().join("q");
        let engine = UploadEngine::open(api(&server), &q, "u1", cfg()).unwrap();
        let first = engine
            .enqueue(UploadRequest {
                reupload_file_name: Some("a.mp4".into()),
                ..reupload(&file)
            })
            .unwrap();
        engine.start();
        wait_for(&engine, &first, UploadState::Done).await;
        engine.shutdown();
        engine.stopped().await;
        drop(engine);
        // The server lost the end of it and asks for the file again
        old.offset.store(100 * KIB as u64, Ordering::SeqCst);
        old.bytes.lock().unwrap().truncate(100 * KIB);
        old.patches.store(0, Ordering::SeqCst);

        // The same content under another name, or other content of the same size under the kept name
        let (again, kept) = if same {
            let copy = dir.path().join("b.mp4");
            std::fs::copy(&file, &copy).unwrap();
            (copy.to_string_lossy().into_owned(), None)
        } else {
            std::fs::create_dir(dir.path().join("other")).unwrap();
            let other = dir.path().join("other/a.mp4");
            std::fs::write(&other, vec![0xEE; size]).unwrap();
            (other.to_string_lossy().into_owned(), Some("a.mp4".to_owned()))
        };
        let engine = UploadEngine::open(api(&server), &q, "u1", cfg()).unwrap();
        let id = engine
            .enqueue(UploadRequest {
                reupload_file_name: kept,
                ..reupload(&again)
            })
            .unwrap();
        engine.start();
        wait_for(&engine, &id, UploadState::Done).await;
        let (used, untouched) = if same { (old, new) } else { (new, old) };
        assert!(
            *used.bytes.lock().unwrap() == std::fs::read(&again).unwrap(),
            "same: {same}"
        );
        assert_eq!(untouched.patches.load(Ordering::SeqCst), 0, "same: {same}");
        engine.shutdown();
    }
}

/// SHA-256 of the first and last MiB: all of it for the small files here.
fn ends(content: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(content)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Another device began the upload. The server's hash of its file decides, whatever the names are; without one the
/// server's name does, before the one the app knows of the video.
#[tokio::test]
async fn upload_of_another_device_goes_on_only_with_the_same_file() {
    let arabic = "\u{623}\u{62d}\u{645}\u{62f}.mp4"; // composed, as most write it
    let from_a_mac = "\u{627}\u{654}\u{62d}\u{645}\u{62f}.mp4"; // the same name, decomposed
    for (what, name, same_hash, app_knows, goes_on) in [
        ("equal hash, another name", Some("x.mp4"), Some(true), None, true),
        ("equal hash, no name", None, Some(true), None, true),
        (
            "another hash, the same name",
            Some(arabic),
            Some(false),
            Some(arabic),
            false,
        ),
        ("no hash, the same name", Some(from_a_mac), None, None, true),
        (
            "no hash, another name than the video's",
            Some("x.mp4"),
            None,
            Some(arabic),
            false,
        ),
    ] {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let size = 300 * KIB;
        let file = video(dir.path(), "copy.mp4", size);
        let content = std::fs::read(&file).unwrap();
        let theirs = if goes_on {
            content.clone()
        } else {
            vec![0xEE; size]
        };
        let mut of = json!({});
        if let Some(name) = name {
            of["tusUploadFileName"] = json!(name);
        }
        if same_hash.is_some() {
            of["tusUploadFileHash"] = json!(ends(&theirs));
        }
        let (old, new) = mount_earlier_of(&server, size, &theirs[..100 * KIB], of).await;
        let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", cfg()).unwrap();
        let id = engine
            .enqueue(UploadRequest {
                file_name: Some(arabic.into()),
                reupload_file_name: app_knows.map(Into::into),
                ..reupload(&file)
            })
            .unwrap();
        engine.start();
        wait_for(&engine, &id, UploadState::Done).await;
        let (used, untouched) = if goes_on { (old, new) } else { (new, old) };
        assert!(
            *used.bytes.lock().unwrap() == content,
            "{what}: the file is not whole"
        );
        assert_eq!(untouched.patches.load(Ordering::SeqCst), 0, "{what}");
        engine.shutdown();
    }
}

/// The server takes two names for two files: the fingerprint and the upload carry the same one, the picked file's.
#[tokio::test]
async fn name_and_hash_of_the_file_go_with_the_fingerprint_and_the_upload() {
    let long = "a".repeat(513);
    for (picked, sent) in [
        (Some("درس.mp4"), "درس.mp4"),
        (None, "copy.mp4"),
        (Some(""), "copy.mp4"),
        (Some(long.as_str()), "copy.mp4"), // the server would refuse it
    ] {
        let server = MockServer::start().await;
        mount_api(&server, 1).await;
        mount_proxy(&server, Arc::new(TusState::default())).await;
        let dir = tempfile::tempdir().unwrap();
        let file = video(dir.path(), "copy.mp4", 300 * KIB);
        let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", cfg()).unwrap();
        let id = engine
            .enqueue(UploadRequest {
                file_name: picked.map(Into::into),
                ..request(&file)
            })
            .unwrap();
        engine.start();
        wait_for(&engine, &id, UploadState::Done).await;
        let reqs = server.received_requests().await.unwrap();
        let at = |path: &str| {
            reqs.iter()
                .find(|r| r.method.as_str() == "POST" && r.url.path() == path)
                .unwrap()
        };
        let body: serde_json::Value =
            serde_json::from_slice(&at("/api/videos/upload/initiate").body).unwrap();
        let hash = ends(&std::fs::read(&file).unwrap());
        assert_eq!(body["fingerprint"]["name"], sent);
        assert_eq!(body["fingerprint"]["hash"], hash.as_str());
        let meta = at("/api/videos/tus")
            .headers
            .get("Upload-Metadata")
            .unwrap()
            .to_str()
            .unwrap();
        let encode = |v: &str| base64::Engine::encode(&base64::engine::general_purpose::STANDARD, v);
        assert!(meta.contains(&format!("filename {},", encode(sent))), "{meta}");
        assert!(meta.contains(&format!("filehash {}", encode(&hash))), "{meta}");
        engine.shutdown();
    }
}

/// Changes the saved upload of the closed queue `q`.
fn edit_saved(q: &std::path::Path, change: impl Fn(&mut serde_json::Value)) {
    let (mut dirs, mut edited) = (vec![q.to_path_buf()], 0);
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(mut m) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            if m.get("file_size").is_some() {
                change(&mut m);
                std::fs::write(&path, m.to_string()).unwrap();
                edited += 1;
            }
        }
    }
    assert_eq!(edited, 1);
}

/// 0.4.0-rc.30 named the app's copy, kept no hash of the ends and sent none. Its upload goes on after the update,
/// also when the server has to give it a new session.
#[tokio::test]
async fn upload_begun_before_the_names_and_hashes_goes_on() {
    let server = MockServer::start().await;
    let size = 300 * KIB;
    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "0b51-copy.mp4", size);
    let content = std::fs::read(&file).unwrap();
    let (old, new) = mount_earlier(&server, size, &content[..100 * KIB]).await;
    let q = dir.path().join("q");
    let engine = UploadEngine::open(api(&server), &q, "u1", cfg()).unwrap();
    let id = engine
        .enqueue(UploadRequest {
            reupload_file_name: Some("0b51-copy.mp4".into()),
            ..reupload(&file)
        })
        .unwrap();
    engine.start();
    wait_for(&engine, &id, UploadState::Done).await;
    engine.shutdown();
    engine.stopped().await;
    drop(engine);
    // As rc.30 left it in the middle
    edit_saved(&q, |m| {
        m["state"] = json!("Uploading");
        m["offset"] = json!(100 * KIB);
        m["last_piece_sent"] = json!(false);
        m.as_object_mut().unwrap().remove("ends_hash").unwrap();
        m["request"]
            .as_object_mut()
            .unwrap()
            .remove("reupload_file_name")
            .unwrap();
    });
    old.offset.store(100 * KIB as u64, Ordering::SeqCst);
    old.bytes.lock().unwrap().truncate(100 * KIB);
    old.patches.store(0, Ordering::SeqCst);
    Mock::given(method("HEAD"))
        .and(path("/api/videos/tus/old.vF"))
        .respond_with(ResponseTemplate::new(404))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;

    let engine = UploadEngine::open(api(&server), &q, "u1", cfg()).unwrap();
    engine.start();
    wait_for(&engine, &id, UploadState::Done).await;
    assert!(*old.bytes.lock().unwrap() == content);
    assert_eq!(old.patches.load(Ordering::SeqCst), 1, "only what was missing");
    assert_eq!(new.patches.load(Ordering::SeqCst), 0);
    engine.shutdown();
}

/// The answer to the request that created the upload is lost, and the server still names the earlier one, which has
/// bytes of another file: that one is not taken for the new one.
#[tokio::test]
async fn lost_answer_to_create_does_not_lead_into_the_earlier_upload() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/videos/tus"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    let size = 300 * KIB;
    let (old, new) = mount_earlier(&server, size, &[0xEE; 100 * KIB]).await;
    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", size);
    let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", cfg()).unwrap();
    let id = engine.enqueue(reupload(&file)).unwrap();
    engine.start();
    wait_for(&engine, &id, UploadState::Done).await;
    assert!(*new.bytes.lock().unwrap() == std::fs::read(&file).unwrap());
    assert_eq!(old.patches.load(Ordering::SeqCst), 0);
    engine.shutdown();
}

/// With hashing of the whole file turned off, a file chosen again for an upload the server has is known by its ends,
/// or by its name when the upload began before those were kept.
#[tokio::test]
async fn file_chosen_again_without_a_hash_is_compared_too() {
    let server = MockServer::start().await;
    let size = 300 * KIB;
    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", size);
    let content = std::fs::read(&file).unwrap();
    mount_earlier(&server, size, &content[..100 * KIB]).await;
    Mock::given(method("PATCH"))
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .mount(&server)
        .await;
    let c = UploadConfig {
        compute_checksum: false,
        ..cfg()
    };
    let q = dir.path().join("q");
    let engine = UploadEngine::open(api(&server), &q, "u1", c.clone()).unwrap();
    let id = engine
        .enqueue(UploadRequest {
            reupload_file_name: Some("a.mp4".into()),
            ..reupload(&file)
        })
        .unwrap();
    engine.start();
    for _ in 0..400 {
        if engine.get(&id).unwrap().unwrap().upload_url.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    engine.pause(&id).unwrap();
    engine.shutdown();
    engine.stopped().await;
    drop(engine);

    let write = |name: &str, bytes: &[u8]| {
        let path = dir.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        path.to_string_lossy().into_owned()
    };
    let other = vec![0xEE; size];
    let engine = UploadEngine::open(api(&server), &q, "u1", c.clone()).unwrap();
    let refused = engine
        .choose_file(&id, &write("1/a.mp4", &other))
        .await
        .unwrap_err();
    assert_eq!(
        refused.code(),
        Some("source_changed"),
        "other content under the same name"
    );
    engine
        .choose_file(&id, &write("2/b.mp4", &content))
        .await
        .unwrap();
    engine.pause(&id).unwrap();
    engine.shutdown();
    engine.stopped().await;
    drop(engine);

    edit_saved(&q, |m| m["ends_hash"] = json!(null));
    let engine = UploadEngine::open(api(&server), &q, "u1", c).unwrap();
    let refused = engine
        .choose_file(&id, &write("3/c.mp4", &other))
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Some("source_changed"), "another name");
    engine
        .choose_file(&id, &write("4/b.mp4", &content))
        .await
        .unwrap();
    engine.shutdown();
}

#[tokio::test]
async fn reupload_of_a_different_size_starts_a_new_upload() {
    let server = MockServer::start().await;
    let tus = Arc::new(TusState::default());
    mount_api(&server, 0).await;
    mount_proxy(&server, tus.clone()).await;
    mount_reupload_resume(
        &server,
        json!({"videoId": "vF", "tusSessionId": "s1", "tusUploadId": "old.vF",
               "tusUploadFileSize": 999, "expiresAt": "2099-01-01T00:00:00Z",
               "chunkSize": 1, "minChunkSize": 256 * KIB, "resumable": true,
               "videoMetadata": {"title": "t", "uploadStatus": "failed"}}),
        1,
    )
    .await;
    Mock::given(path("/api/videos/tus/old.vF"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", 300 * KIB);
    let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", cfg()).unwrap();
    let id = engine.enqueue(reupload(&file)).unwrap();
    engine.start();
    let m = wait_for(&engine, &id, UploadState::Done).await;
    assert!(m.upload_url.unwrap().ends_with("/api/videos/tus/s1"));
    assert_eq!(*tus.bytes.lock().unwrap(), std::fs::read(&file).unwrap());
    engine.shutdown();
}

#[tokio::test]
async fn reupload_refusals_fail_at_once_with_their_code() {
    let cases = [
        (
            409,
            json!({"success": false, "completed": true, "error": "Upload has already been completed."}),
            "conflict",
            Some("completed"),
        ),
        (
            409,
            json!({"success": false, "code": "import_reupload", "error": "import"}),
            "conflict",
            Some("import_reupload"),
        ),
        (
            404,
            json!({"success": false, "error": "Video not found. Please initiate a new upload."}),
            "not_found",
            None,
        ),
    ];
    for (status, body, kind, code) in cases {
        let server = MockServer::start().await;
        mount_api(&server, 0).await;
        Mock::given(method("GET"))
            .and(path("/api/videos/upload/resume/vF"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .expect(1) // final: never retried
            .mount(&server)
            .await;
        Mock::given(path_regex("^/api/videos/tus"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let file = video(dir.path(), "a.mp4", 64 * KIB);
        let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", cfg()).unwrap();
        let id = engine.enqueue(reupload(&file)).unwrap();
        engine.start();
        let m = wait_for(&engine, &id, UploadState::Failed).await;
        assert_eq!(m.last_error_kind.as_deref(), Some(kind), "{status}");
        assert_eq!(m.last_error_code.as_deref(), code, "{status}");
        assert_eq!(m.attempts, 0, "{status}");
        tokio::time::sleep(Duration::from_millis(100)).await;
        engine.shutdown();
        server.verify().await;
    }
}

#[tokio::test]
async fn reupload_survives_a_restart_without_asking_for_another_session() {
    let server = MockServer::start().await;
    let tus = Arc::new(TusState::default());
    mount_api(&server, 0).await;
    mount_proxy(&server, tus.clone()).await;
    mount_reupload_resume(
        &server,
        json!({"videoId": "vF", "tusSessionId": "s1", "expiresAt": "2099-01-01T00:00:00Z",
               "chunkSize": 1, "minChunkSize": 256 * KIB, "resumable": false,
               "videoMetadata": {"title": "t", "uploadStatus": "uploading"}}),
        1, // one session across both launches
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", 700 * KIB);
    let store = dir.path().join("q");

    let id = {
        let mut slow = cfg();
        slow.bandwidth_bytes_per_sec = Some(400 * KIB as u64);
        let engine = UploadEngine::open(api(&server), &store, "u1", slow).unwrap();
        let id = engine.enqueue(reupload(&file)).unwrap();
        engine.start();
        for _ in 0..400 {
            if tus.patches.load(Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        engine.shutdown();
        tokio::time::sleep(Duration::from_millis(100)).await;
        id
    };
    let sent_before = tus.offset.load(Ordering::SeqCst);
    assert!(sent_before > 0 && sent_before < 700 * KIB as u64);

    let engine = UploadEngine::open(api(&server), &store, "u1", cfg()).unwrap();
    let reloaded = engine.get(&id).unwrap().unwrap();
    assert_eq!(reloaded.request.reupload_video_id.as_deref(), Some("vF"));
    assert_eq!(reloaded.video_id.as_deref(), Some("vF"));
    engine.start();
    let m = wait_for(&engine, &id, UploadState::Done).await;
    assert_eq!(m.video_id.as_deref(), Some("vF"));
    assert_eq!(*tus.bytes.lock().unwrap(), std::fs::read(&file).unwrap());
    engine.shutdown();
}

#[tokio::test]
async fn reupload_with_an_unusable_video_id_is_refused() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", 64 * KIB);
    let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", cfg()).unwrap();
    for bad in ["", " ", " vF", "vF\n", ".", ".."] {
        let mut request = request(&file);
        request.reupload_video_id = Some(bad.into());
        assert!(
            matches!(engine.enqueue(request), Err(Error::InvalidInput { .. })),
            "{bad:?}"
        );
    }
    assert!(engine.list().unwrap().is_empty());
    engine.shutdown();
}

#[tokio::test]
async fn reupload_whose_earlier_upload_is_lost_starts_a_new_one_in_the_same_video() {
    let server = MockServer::start().await;
    let tus = Arc::new(TusState::default());
    mount_api(&server, 0).await;
    mount_proxy(&server, tus.clone()).await;
    let size = 300 * KIB;
    // A needs_reupload video: the server keeps naming its earlier upload, whose bytes are gone.
    mount_reupload_resume(
        &server,
        json!({"videoId": "vF", "tusSessionId": "s9", "tusUploadId": "s9.vF",
               "tusUploadFileSize": size, "expiresAt": "2099-01-01T00:00:00Z",
               "chunkSize": 1, "minChunkSize": 256 * KIB, "resumable": true,
               "videoMetadata": {"title": "t", "uploadStatus": "failed"}}),
        2, // the first session, then once more after the 404
    )
    .await;
    Mock::given(path("/api/videos/tus/s9.vF"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", size);
    let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", cfg()).unwrap();
    let id = engine
        .enqueue(UploadRequest {
            reupload_file_name: Some("a.mp4".into()),
            ..reupload(&file)
        })
        .unwrap();
    engine.start();
    let m = wait_for(&engine, &id, UploadState::Done).await;
    assert_eq!(m.video_id.as_deref(), Some("vF"));
    assert!(m.upload_url.unwrap().ends_with("/api/videos/tus/s1"));
    assert_eq!(*tus.bytes.lock().unwrap(), std::fs::read(&file).unwrap());
    let reqs = server.received_requests().await.unwrap();
    let create = reqs
        .iter()
        .find(|r| r.method.as_str() == "POST" && r.url.path() == "/api/videos/tus")
        .unwrap();
    let meta = create.headers.get("Upload-Metadata").unwrap().to_str().unwrap();
    assert!(meta.contains("tusSessionId czk="), "{meta}");
    assert!(meta.contains("videoId dkY="), "{meta}");
    engine.shutdown();
}

#[tokio::test]
async fn video_finished_by_another_upload_ends_when_its_own_is_gone() {
    let server = MockServer::start().await;
    mount_api(&server, 1).await;
    Mock::given(method("POST"))
        .and(path("/api/videos/tus"))
        .respond_with(ResponseTemplate::new(201).insert_header("Location", "/api/videos/tus/s1"))
        .mount(&server)
        .await;
    Mock::given(path("/api/videos/tus/s1"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/videos/upload/resume/v1"))
        .respond_with(ResponseTemplate::new(409).set_body_json(
            json!({"success": false, "completed": true, "error": "Upload has already been completed."}),
        ))
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", 64 * KIB);
    let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", cfg()).unwrap();
    let id = engine.enqueue(request(&file)).unwrap();
    engine.start();
    let m = wait_for(&engine, &id, UploadState::Done).await;
    assert_eq!((m.attempts, m.last_error), (0, None));
    assert_eq!(requests(&server, "POST", "/api/videos/upload/complete").await, 0);
    engine.shutdown();
}

async fn requests(server: &MockServer, verb: &str, at: &str) -> usize {
    let all = server.received_requests().await.unwrap();
    all.iter()
        .filter(|r| r.method.as_str() == verb && r.url.path() == at)
        .count()
}

/// The server closed the video's upload: `409 "Upload already completed"`, which has no code and no offset.
fn closed() -> ResponseTemplate {
    ResponseTemplate::new(409).set_body_json(json!({"error": "Upload already completed"}))
}

async fn mount_finished(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/api/videos/upload/resume/v1"))
        .respond_with(ResponseTemplate::new(409).set_body_json(
            json!({"success": false, "completed": true, "error": "Upload has already been completed."}),
        ))
        .expect(1)
        .mount(server)
        .await;
}

/// Another upload finishes the same video: pieces and new uploads are refused, while HEAD keeps giving an old place.
#[tokio::test]
async fn video_finished_by_another_upload_ends_as_done() {
    for creates in [true, false] {
        let server = MockServer::start().await;
        mount_api(&server, 1).await;
        mount_finished(&server).await;
        let create = if creates {
            ResponseTemplate::new(201).insert_header("Location", "/api/videos/tus/s1")
        } else {
            closed()
        };
        Mock::given(method("POST"))
            .and(path("/api/videos/tus"))
            .respond_with(create)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("HEAD"))
            .respond_with(ResponseTemplate::new(200).insert_header("Upload-Offset", "0"))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .respond_with(closed())
            .expect(u64::from(creates))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let file = video(dir.path(), "a.mp4", 64 * KIB);
        let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", cfg()).unwrap();
        let id = engine.enqueue(request(&file)).unwrap();
        engine.start();
        let m = wait_for(&engine, &id, UploadState::Done).await;
        assert_eq!((m.offset, m.last_error), (m.file_size, None));
        // Completing would save this file's size over that of the one the video has
        assert_eq!(requests(&server, "POST", "/api/videos/upload/complete").await, 0);
        engine.shutdown();
    }
}

/// The last piece arrived and its answer was lost; sent again, it is refused. These are our bytes: they are completed.
#[tokio::test]
async fn own_last_piece_refused_the_second_time_is_completed() {
    let server = MockServer::start().await;
    mount_api(&server, 1).await;
    mount_finished(&server).await;
    Mock::given(method("POST"))
        .and(path("/api/videos/tus"))
        .respond_with(ResponseTemplate::new(201).insert_header("Location", "/api/videos/tus/s1"))
        .mount(&server)
        .await;
    Mock::given(method("HEAD"))
        .respond_with(ResponseTemplate::new(200).insert_header("Upload-Offset", "0"))
        .mount(&server)
        .await;
    // As a proxy in between answers for a server whose answer it lost
    Mock::given(method("PATCH"))
        .respond_with(ResponseTemplate::new(502))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .respond_with(closed())
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", 64 * KIB);
    let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", cfg()).unwrap();
    let id = engine.enqueue(request(&file)).unwrap();
    engine.start();
    wait_for(&engine, &id, UploadState::Done).await;
    assert_eq!(requests(&server, "PATCH", "/api/videos/tus/s1").await, 2);
    assert_eq!(requests(&server, "POST", "/api/videos/upload/complete").await, 1);
    engine.shutdown();
}

/// A 409 that names where the server's bytes end is only that: no new session is asked for.
#[tokio::test]
async fn refused_piece_goes_on_from_the_place_the_server_names() {
    let server = MockServer::start().await;
    let tus = Arc::new(TusState::default());
    mount_api(&server, 1).await;
    Mock::given(path_regex("^/api/videos/upload/resume/"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    let file_size = 300 * KIB;
    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", file_size);
    let begun = std::fs::read(&file).unwrap()[..100].to_vec();
    let there = tus.clone();
    Mock::given(method("PATCH"))
        .respond_with(move |_: &Request| {
            there.bytes.lock().unwrap().clone_from(&begun);
            there.offset.store(100, Ordering::SeqCst);
            ResponseTemplate::new(409).insert_header("Upload-Offset", "100")
        })
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mount_proxy(&server, tus.clone()).await;

    let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", cfg()).unwrap();
    let id = engine.enqueue(request(&file)).unwrap();
    engine.start();
    wait_for(&engine, &id, UploadState::Done).await;
    assert_eq!(*tus.bytes.lock().unwrap(), std::fs::read(&file).unwrap());
    engine.shutdown();
}

/// `job_in_progress` passes by itself, also when that takes longer than a refusal is tried again.
#[tokio::test]
async fn busy_video_is_waited_for() {
    let server = MockServer::start().await;
    let tus = Arc::new(TusState::default());
    let mut cfg = cfg();
    cfg.max_attempts = 2;
    cfg.retry_base = Duration::from_millis(5);
    for (verb, at) in [
        ("POST", "/api/videos/upload/initiate"),
        ("POST", "/api/videos/upload/complete"),
    ] {
        Mock::given(method(verb))
            .and(path(at))
            .respond_with(ResponseTemplate::new(409).set_body_json(
                json!({"success": false, "code": "job_in_progress", "error": "busy", "message": "busy"}),
            ))
            .up_to_n_times(4)
            .expect(4)
            .mount(&server)
            .await;
    }
    mount_api(&server, 1).await;
    mount_proxy(&server, tus.clone()).await;

    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", 64 * KIB);
    let engine = UploadEngine::open(api(&server), dir.path().join("q"), "u1", cfg).unwrap();
    let id = engine.enqueue(request(&file)).unwrap();
    engine.start();
    let m = wait_for(&engine, &id, UploadState::Done).await;
    assert_eq!(m.refusals, 0);
    engine.shutdown();
}

#[tokio::test]
async fn batch_initiate_sends_a_fingerprint_for_each_file() {
    use aun_api::{
        PostUploadBatchInitiateEndpointBody, PostUploadBatchInitiateEndpointBodyVideosItem,
        PostUploadBatchInitiateEndpointParams,
    };

    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let paths = [
        (
            "small.mp4",
            3,
            "ae4b3280e56e2faf83f414a6e3dabe9d5fbe18976544c05fed121accb85b53fc",
        ),
        (
            "large.mp4",
            2 * 1024 * 1024 + 1,
            "a2a0582e4e340753aad3fe41c5698d51c28872139270c14db322b1e5765f11d5",
        ),
    ];
    let files = paths.map(|(name, size, _)| std::path::PathBuf::from(video(dir.path(), name, size)));
    Mock::given(method("POST"))
        .and(path("/api/videos/upload/batch/initiate"))
        .and(header("channelId", "ch1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"success":true,"result":[]})))
        .expect(1)
        .mount(&server)
        .await;
    aun_upload::initiate_batch(
        &api(&server),
        &PostUploadBatchInitiateEndpointParams {
            header_channel_id: Some("ch1".into()),
        },
        PostUploadBatchInitiateEndpointBody {
            videos: paths
                .iter()
                .map(|(name, _, _)| PostUploadBatchInitiateEndpointBodyVideosItem {
                    title: (*name).into(),
                    mime_type: "video/mp4".into(),
                    ..Default::default()
                })
                .collect(),
            shared_metadata: None,
        },
        files.to_vec(),
    )
    .await
    .unwrap();

    let sent = server.received_requests().await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&sent[0].body).unwrap();
    for (index, (name, size, hash)) in paths.into_iter().enumerate() {
        let (_, last_modified) = aun_upload::file_identity(&files[index]).unwrap();
        assert_eq!(body["videos"][index]["fileSize"], size as f64);
        assert_eq!(
            body["videos"][index]["fingerprint"],
            json!({
                "name": name, "size": size, "lastModified": last_modified, "hash": hash,
            })
        );
    }
}

type Hook = Box<dyn FnOnce(&UploadEngine, &str) + Send>;

/// Runs an action on the upload at an exact point of its run, once.
#[derive(Default)]
struct At {
    upload: std::sync::OnceLock<(UploadEngine, String)>,
    hook: Mutex<Option<Hook>>,
    ran: tokio::sync::Notify,
}
impl At {
    fn new(hook: Hook) -> Arc<Self> {
        Arc::new(Self {
            hook: Mutex::new(Some(hook)),
            ..Default::default()
        })
    }
    /// Whether the hook ran now.
    fn run(&self) -> bool {
        let Some(hook) = self.hook.lock().unwrap().take() else {
            return false;
        };
        let (engine, id) = self.upload.get().unwrap();
        hook(engine, id);
        self.ran.notify_one();
        true
    }
    async fn wait(&self) {
        tokio::time::timeout(Duration::from_secs(10), self.ran.notified())
            .await
            .expect("the hook never ran");
    }
}

/// Runs the hook when the worker, not the scheduler, first asks for the network. The worker asks
/// between checking for a pause and setting `Hashing`, with no await in between.
struct NetHook {
    at: Arc<At>,
    online_after: bool,
    scheduler: std::sync::OnceLock<tokio::task::Id>,
}
impl Connectivity for NetHook {
    fn current(&self) -> NetworkState {
        let task = tokio::task::id();
        let worker = *self.scheduler.get_or_init(|| task) != task;
        let ran = worker && self.at.run();
        NetworkState {
            online: !ran || self.online_after,
            metered: false,
        }
    }
}

/// Runs the hook while the server handles a request, then answers it.
struct Responding(Arc<At>, serde_json::Value);
impl Respond for Responding {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        self.0.run();
        ResponseTemplate::new(200).set_body_json(json!({"success": true, "result": self.1}))
    }
}

fn pause(engine: &UploadEngine, id: &str) {
    engine.pause(id).unwrap();
}

/// `cancel` up to its first network wait: the state is set by then.
fn cancel(engine: &UploadEngine, id: &str) {
    use futures_util::FutureExt;
    if let Some(result) = engine.cancel(id).now_or_never() {
        result.unwrap();
    }
}

/// Shuts the engine down, waits until its last run has ended and returns the engine a restarted app
/// would have.
async fn restart(engine: &UploadEngine, server: &MockServer, store: &std::path::Path) -> UploadEngine {
    engine.shutdown();
    tokio::time::timeout(Duration::from_secs(10), engine.stopped())
        .await
        .expect("the run never ended");
    UploadEngine::open(api(server), store, "u1", cfg()).unwrap()
}

fn state(engine: &UploadEngine, id: &str) -> UploadState {
    engine.get(id).unwrap().unwrap().state
}

async fn stop_at_the_network_check(
    online_after: bool,
    stop: fn(&UploadEngine, &str),
    want: UploadState,
) -> (MockServer, tempfile::TempDir, UploadEngine, String) {
    let server = MockServer::start().await;
    mount_api(&server, u64::from(want == UploadState::Paused)).await;
    mount_proxy(&server, Arc::new(TusState::default())).await;
    let dir = tempfile::tempdir().unwrap();
    let file = video(dir.path(), "a.mp4", 100 * KIB);
    let at = At::new(Box::new(stop));
    let engine = UploadEngine::open_with(
        api(&server),
        dir.path().join("q"),
        "u1",
        cfg(),
        Arc::new(NetHook {
            at: at.clone(),
            online_after,
            scheduler: Default::default(),
        }),
        Arc::new(SystemClock),
    )
    .unwrap();
    let id = engine.enqueue(request(&file)).unwrap();
    assert!(at.upload.set((engine.clone(), id.clone())).is_ok());
    engine.start();
    // The test runs on one thread, so it goes on only once the worker has awaited or ended.
    at.wait().await;
    assert_eq!(state(&engine, &id), want, "online after: {online_after}");
    (server, dir, engine, id)
}

#[tokio::test]
async fn pause_just_before_hashing_is_kept() {
    let (_server, _dir, engine, id) = stop_at_the_network_check(true, pause, UploadState::Paused).await;
    engine.resume(&id).unwrap();
    wait_for(&engine, &id, UploadState::Done).await;
    engine.shutdown();
}

#[tokio::test]
async fn cancel_just_before_hashing_is_kept() {
    let (server, dir, engine, id) = stop_at_the_network_check(true, cancel, UploadState::Cancelled).await;
    let engine = restart(&engine, &server, &dir.path().join("q")).await;
    assert_eq!(state(&engine, &id), UploadState::Cancelled);
}

#[tokio::test]
async fn pause_and_cancel_as_the_network_goes_are_kept() {
    let (_server, _dir, engine, id) = stop_at_the_network_check(false, pause, UploadState::Paused).await;
    engine.resume(&id).unwrap();
    wait_for(&engine, &id, UploadState::Done).await;
    engine.shutdown();
    let (_server, _dir, engine, _) = stop_at_the_network_check(false, cancel, UploadState::Cancelled).await;
    engine.shutdown();
}

/// Uploads a small file, running `hook` while the server handles `initiate` or `complete`.
async fn upload_with_hook(
    server: &MockServer,
    dir: &std::path::Path,
    request_path: &str,
    hook: Hook,
) -> (Arc<At>, Arc<Events>, UploadEngine, String) {
    let at = At::new(hook);
    Mock::given(method("POST"))
        .and(path(request_path))
        .respond_with(Responding(
            at.clone(),
            json!({"videoId": "v1", "tusSessionId": "s1", "chunkSize": 1, "minChunkSize": 256 * KIB, "status": "processing", "message": "ok"}),
        ))
        .expect(1)
        .mount(server)
        .await;
    mount_api(server, u64::from(!request_path.ends_with("initiate"))).await;
    mount_proxy(server, Arc::new(TusState::default())).await;
    let file = video(dir, "a.mp4", 100 * KIB);
    let engine = UploadEngine::open(api(server), dir.join("q"), "u1", cfg()).unwrap();
    let events = Arc::new(Events::default());
    engine.add_listener(events.clone());
    let id = engine.enqueue(request(&file)).unwrap();
    assert!(at.upload.set((engine.clone(), id.clone())).is_ok());
    engine.start();
    at.wait().await;
    (at, events, engine, id)
}

#[tokio::test]
async fn pause_and_cancel_during_initiate_are_kept() {
    for (stop, want) in [
        (pause as fn(&UploadEngine, &str), UploadState::Paused),
        (cancel, UploadState::Cancelled),
    ] {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let (_, _, engine, id) =
            upload_with_hook(&server, dir.path(), "/api/videos/upload/initiate", Box::new(stop)).await;
        let restarted = restart(&engine, &server, &dir.path().join("q")).await;
        let m = restarted.get(&id).unwrap().unwrap();
        assert_eq!(m.state, want);
        assert_eq!(m.video_id.as_deref(), Some("v1"), "the session is kept");
        let sent = server.received_requests().await.unwrap();
        assert!(
            sent.iter().all(|r| r.url.path() != "/api/videos/tus"),
            "no upload is created after a {want:?}"
        );
        if want == UploadState::Paused {
            restarted.start();
            restarted.resume(&id).unwrap();
            wait_for(&restarted, &id, UploadState::Done).await;
        }
        restarted.shutdown();
    }
}

#[tokio::test]
async fn resume_while_the_paused_run_is_still_ending_uploads() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let hook: Hook = Box::new(|engine, id| {
        engine.pause(id).unwrap();
        engine.resume(id).unwrap();
    });
    let (_, _, engine, id) = upload_with_hook(&server, dir.path(), "/api/videos/upload/initiate", hook).await;
    wait_for(&engine, &id, UploadState::Done).await;
    engine.shutdown();
}

#[tokio::test]
async fn cancel_while_completing_is_kept() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (_, events, engine, id) = upload_with_hook(
        &server,
        dir.path(),
        "/api/videos/upload/complete",
        Box::new(cancel),
    )
    .await;
    let engine = restart(&engine, &server, &dir.path().join("q")).await;
    assert_eq!(state(&engine, &id), UploadState::Cancelled);
    assert!(!events.states.lock().unwrap().contains(&UploadState::Done));
}

/// The server has the whole video by then: there is nothing left to pause.
#[tokio::test]
async fn pause_while_completing_or_later_ends_done() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (_, events, engine, id) = upload_with_hook(
        &server,
        dir.path(),
        "/api/videos/upload/complete",
        Box::new(pause),
    )
    .await;
    wait_for(&engine, &id, UploadState::Done).await;
    engine.pause(&id).unwrap();
    assert_eq!(state(&engine, &id), UploadState::Done);
    assert_eq!(events.states.lock().unwrap().last(), Some(&UploadState::Done));
    engine.shutdown();
}
