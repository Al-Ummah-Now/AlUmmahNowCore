//! Two tenants on one device through the public surface: neither reads, sends or signs in to the
//! other, and an install from before tenants existed keeps everything as `default`.
#![allow(clippy::unwrap_used, clippy::expect_used, deprecated)]

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use aun_core::*;
use base64::Engine;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[derive(Default)]
struct Keychain(Mutex<BTreeMap<String, Vec<u8>>>);

impl Keychain {
    fn snapshot(&self) -> BTreeMap<String, Vec<u8>> {
        self.0.lock().unwrap().clone()
    }
}

impl SecureStorage for Keychain {
    fn get(&self, key: String) -> Result<Option<Vec<u8>>, AunError> {
        Ok(self.0.lock().unwrap().get(&key).cloned())
    }
    fn set(&self, key: String, value: Vec<u8>) -> Result<(), AunError> {
        self.0.lock().unwrap().insert(key, value);
        Ok(())
    }
    fn delete(&self, key: String) -> Result<(), AunError> {
        self.0.lock().unwrap().remove(&key);
        Ok(())
    }
    fn list(&self, prefix: String) -> Result<Vec<String>, AunError> {
        let all = self.snapshot();
        Ok(all.into_keys().filter(|k| k.starts_with(&prefix)).collect())
    }
}

fn jwt(claims: serde_json::Value) -> String {
    let e = |v: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v);
    format!("{}.{}.sig", e(b"{}"), e(claims.to_string().as_bytes()))
}

fn token(tenant: Option<&str>) -> String {
    let mut claims = serde_json::json!({"sub": "u1", "email": "u1@example.org"});
    if let Some(t) = tenant {
        claims["tenant_id"] = t.into();
    }
    jwt(claims)
}

fn tenant(id: &str, server: &MockServer) -> Arc<Tenant> {
    Tenant::new(TenantConfig {
        id: id.into(),
        auth: server.uri(),
        api: server.uri(),
        admin_api: None,
        web: None,
        short_links: None,
        zones: vec![],
    })
    .unwrap()
}

fn auth_config(issuer: &str) -> AuthConfig {
    AuthConfig {
        issuer: issuer.into(),
        client_id: "app".into(),
        redirect_uri: "app://auth/callback".into(),
        scopes: vec![],
        authorization_endpoint: None,
        token_endpoint: None,
        device_authorization_endpoint: None,
        revocation_endpoint: None,
        install_id: None,
    }
}

fn api_config(base_url: &str) -> ApiClientConfig {
    ApiClientConfig {
        base_url: base_url.into(),
        user_agent: None,
        locale: None,
        timeout_ms: None,
        max_attempts: Some(1),
        client: None,
    }
}

fn get_call() -> PathCall {
    PathCall {
        method: "GET".into(),
        path_template: "/api/x".into(),
        ..Default::default()
    }
}

fn is_wrong_tenant<T>(r: Result<T, AunError>) -> bool {
    matches!(r, Err(AunError::Unauthorized { code: Some(c), .. }) if c == "wrong_tenant")
}

async fn grants(server: &MockServer, access: String) {
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": access, "refresh_token": "r", "token_type": "bearer", "expires_in": 3600
        })))
        .mount(server)
        .await;
}

async fn sign_in(auth: &AuthManager) -> Result<AccountInfo, AunError> {
    let state = auth.begin_login().unwrap().state;
    auth.complete_login(format!("app://auth/callback?code=c&state={state}"))
        .await
}

struct Fixed(String);
impl TokenSource for Fixed {
    fn access_token(&self) -> Option<String> {
        Some(self.0.clone())
    }
    fn refresh(&self) -> Result<Option<String>, AunError> {
        Ok(Some(self.0.clone()))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn two_tenants_never_share_a_sign_in() {
    let (a, b) = (MockServer::start().await, MockServer::start().await);
    grants(&a, token(None)).await;
    grants(&b, token(Some("testbrand"))).await;
    let (ta, tb) = (tenant("default", &a), tenant("testbrand", &b));
    let keys = Arc::new(Keychain::default());

    let auth_a = AuthManager::for_tenant(ta.clone(), auth_config(&a.uri()), keys.clone()).unwrap();
    let auth_b = AuthManager::for_tenant(tb.clone(), auth_config(&b.uri()), keys.clone()).unwrap();
    assert_eq!(auth_b.tenant_id(), "testbrand");
    sign_in(&auth_a).await.unwrap();
    assert!(auth_b.accounts().unwrap().is_empty());
    sign_in(&auth_b).await.unwrap();
    let keys_now: Vec<_> = keys.snapshot().into_keys().collect();
    assert_eq!(
        keys_now,
        [
            "aun-tenants/testbrand/aun/auth/account/u1",
            "aun-tenants/testbrand/aun/auth/active",
            "aun/auth/account/u1",
            "aun/auth/active",
        ]
    );

    // The same person, signed in to both: signing out of one leaves the other.
    auth_a.sign_out("u1".into()).unwrap();
    assert_eq!(auth_b.accounts().unwrap().len(), 1);
    assert!(auth_b.access_token().await.unwrap().is_some());

    // A manager only talks to its own tenant's hosts.
    assert!(is_wrong_tenant(AuthManager::for_tenant(
        tb.clone(),
        auth_config(&a.uri()),
        keys.clone()
    )));
    let mut foreign = auth_config(&b.uri());
    foreign.token_endpoint = Some(format!("{}/token", a.uri()));
    assert!(is_wrong_tenant(AuthManager::for_tenant(
        tb.clone(),
        foreign,
        keys.clone()
    )));
    assert!(is_wrong_tenant(auth_b.api_client(api_config(&a.uri()), None)));
    assert_eq!(
        auth_b.api_client(api_config(&b.uri()), None).unwrap().tenant_id(),
        "testbrand"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_of_another_tenant_is_refused_everywhere() {
    let server = MockServer::start().await;
    grants(&server, token(Some("default"))).await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .expect(1) // the one request with the right token
        .mount(&server)
        .await;
    let brand = tenant("testbrand", &server);
    let keys = Arc::new(Keychain::default());

    // At sign-in: nothing is stored.
    let auth = AuthManager::for_tenant(brand.clone(), auth_config(&server.uri()), keys.clone()).unwrap();
    assert!(is_wrong_tenant(sign_in(&auth).await));
    assert!(keys.snapshot().is_empty());

    // In an app's own token source: nothing is sent.
    for t in [token(Some("default")), token(None), "opaque".into()] {
        let client =
            ApiClient::for_tenant(brand.clone(), api_config(&server.uri()), Some(Arc::new(Fixed(t))))
                .unwrap();
        assert!(is_wrong_tenant(client.request_path(get_call()).await));
    }
    let old = ApiClient::new(
        api_config(&server.uri()),
        Some(Arc::new(Fixed(token(Some("testbrand"))))),
    )
    .unwrap();
    assert!(is_wrong_tenant(old.request_path(get_call()).await));
    ApiClient::for_tenant(
        brand,
        api_config(&server.uri()),
        Some(Arc::new(Fixed(token(Some("testbrand"))))),
    )
    .unwrap()
    .request_path(get_call())
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stored_session_copied_to_another_tenant_is_refused() {
    let (a, b) = (MockServer::start().await, MockServer::start().await);
    grants(&a, token(None)).await;
    let keys = Arc::new(Keychain::default());
    let auth_a = AuthManager::for_tenant(tenant("default", &a), auth_config(&a.uri()), keys.clone()).unwrap();
    sign_in(&auth_a).await.unwrap();
    for (k, v) in keys.snapshot() {
        keys.set(format!("aun-tenants/testbrand/{k}"), v).unwrap();
    }
    let auth_b =
        AuthManager::for_tenant(tenant("testbrand", &b), auth_config(&b.uri()), keys.clone()).unwrap();
    assert!(auth_b.accounts().unwrap().is_empty());
    assert_eq!(auth_b.active_account().unwrap(), None);
    assert_eq!(auth_b.access_token().await.unwrap(), None);
    assert_eq!(auth_b.token_for_account("u1".into(), true).await.unwrap(), None);
    assert!(b.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refresh_that_answers_with_another_tenants_token_is_refused() {
    let server = MockServer::start().await;
    Mock::given(body_string_contains("grant_type=authorization_code"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": token(Some("testbrand")), "refresh_token": "r", "token_type": "bearer", "expires_in": 3600
        })))
        .mount(&server)
        .await;
    Mock::given(body_string_contains("grant_type=refresh_token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": token(Some("default")), "token_type": "bearer", "expires_in": 3600
        })))
        .mount(&server)
        .await;
    let auth = AuthManager::for_tenant(
        tenant("testbrand", &server),
        auth_config(&server.uri()),
        Arc::new(Keychain::default()),
    )
    .unwrap();
    sign_in(&auth).await.unwrap();
    assert_eq!(auth.token_for_account("u1".into(), true).await.unwrap(), None);
    assert!(auth.accounts().unwrap()[0].needs_reauth);
}

/// What Core 0.4.0-rc.22 left on a device: read by the new constructors, and unchanged on disk.
#[tokio::test(flavor = "multi_thread")]
async fn an_existing_install_keeps_its_sign_in_files_and_queue() {
    let server = MockServer::start().await;
    let default = tenant("default", &server);
    let keys = Arc::new(Keychain::default());
    let account = format!(
        r#"{{"info":{{"user_id":"u1","email":"u1@example.org","display_name":null,"avatar_url":null,"active_channel_id":"ch1","needs_reauth":false,"added_at_ms":1,"last_used_at_ms":2}},"tokens":{{"access_token":"{}","refresh_token":"r","id_token":null,"expires_at_ms":null,"scope":null}}}}"#,
        token(None)
    );
    keys.set("aun/auth/account/u1".into(), account.clone().into_bytes())
        .unwrap();
    keys.set("aun/auth/active".into(), b"u1".to_vec()).unwrap();
    let before = keys.snapshot();

    let auth = AuthManager::for_tenant(default.clone(), auth_config(&server.uri()), keys.clone()).unwrap();
    let active = auth.active_account().unwrap().unwrap();
    assert_eq!(active.active_channel_id.as_deref(), Some("ch1"));
    assert_eq!(auth.access_token().await.unwrap(), Some(token(None)));
    assert_eq!(keys.snapshot(), before);
    // A rewrite keeps the old record shape, so going back a version still works.
    auth.set_active_channel(Some("ch1".into())).unwrap();
    assert_eq!(keys.snapshot(), before);

    let dir = tempfile::tempdir().unwrap();
    let file = |n: &str| dir.path().join(n).to_string_lossy().into_owned();
    // Written through the old constructors, read through the new ones.
    let client = auth.api_client(api_config(&server.uri()), None).unwrap();
    let write = ApiCall {
        operation_id: "post_LikeCreate".into(),
        path_params: HashMap::from([("id".into(), "v1".into())]),
        ..Default::default()
    };
    OfflineQueue::open(file("queue.json"), "u1".into())
        .unwrap()
        .enqueue(write.clone(), None)
        .unwrap();
    let queue = OfflineQueue::open_for_tenant(default.clone(), file("queue.json"), "u1".into()).unwrap();
    assert_eq!(queue.pending_count(), 1);
    drop(OfflineDownloadStore::open(file("manifest.json")).unwrap());
    drop(OfflineDownloadStore::open_for_tenant(default.clone(), file("manifest.json")).unwrap());
    let old = OfflineSyncEngine::open(file("sync.json"), Some("dev1".into()), client.clone()).unwrap();
    old.record_position("v1".into(), 30_000, 60_000).unwrap();
    old.persist().unwrap();
    drop(old);
    let sync =
        OfflineSyncEngine::open_for_tenant(default.clone(), file("sync.json"), None, client.clone()).unwrap();
    assert_eq!(sync.resume_position_ms("v1".into()), Some(30_000));
    let uploads = UploadEngine::open_for_tenant(
        default,
        client,
        file("uploads"),
        "u1".into(),
        upload_config_default(),
        None,
        None,
    )
    .unwrap();
    uploads.shutdown();
    assert!(dir.path().join("uploads").is_dir());
    assert!(!dir.path().join("aun-tenants").exists());

    // Another tenant given the same paths sees none of it.
    let other_server = MockServer::start().await;
    let other = tenant("testbrand", &other_server);
    let queue_b = OfflineQueue::open_for_tenant(other.clone(), file("queue.json"), "u1".into()).unwrap();
    assert_eq!(queue_b.pending_count(), 0);
    queue_b.enqueue(write, None).unwrap();
    assert!(dir.path().join("aun-tenants/testbrand/queue.json").is_file());
    let client_b = ApiClient::for_tenant(
        other.clone(),
        api_config(&other_server.uri()),
        Some(Arc::new(Fixed(token(Some("testbrand"))))),
    )
    .unwrap();
    let sync_b =
        OfflineSyncEngine::open_for_tenant(other.clone(), file("sync.json"), None, client_b.clone()).unwrap();
    assert_eq!(sync_b.resume_position_ms("v1".into()), None);

    // Neither tenant's client opens or replays the other's store.
    assert!(is_wrong_tenant(queue.flush(client_b.clone()).await));
    assert!(is_wrong_tenant(OfflineSyncEngine::open(
        file("s2.json"),
        None,
        client_b.clone()
    )));
    assert!(is_wrong_tenant(UploadEngine::new(
        client_b,
        file("uploads"),
        "u1".into(),
        upload_config_default(),
        None
    )));
    assert!(is_wrong_tenant(OfflineDownloadStore::open_for_tenant(
        tenant("default", &server),
        file("aun-tenants/testbrand/manifest.json")
    )));
}

#[test]
fn another_tenants_downloads_are_not_orphans() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_string_lossy().into_owned();
    let store = OfflineDownloadStore::open(format!("{root}/manifest.json")).unwrap();
    let orphans = store
        .reconcile_orphaned_paths(
            root,
            vec!["aun-tenants/testbrand/v1/a.mp4".into(), "v2/a.mp4".into()],
        )
        .unwrap();
    assert_eq!(orphans, ["v2/a.mp4"]);
}

#[test]
fn links_and_telemetry_stay_on_the_tenants_hosts() {
    let t = Tenant::new(TenantConfig {
        id: "testbrand".into(),
        auth: "auth.testbrand.test".into(),
        api: "api.testbrand.test".into(),
        admin_api: None,
        web: None,
        short_links: Some("go.testbrand.test".into()),
        zones: vec![],
    })
    .unwrap();
    let video = ShortLinkTarget::Video { id: "v1".into() };
    let link = t.short_link(video.clone(), ShortLinkOptions::default()).unwrap();
    assert_eq!(link, "https://go.testbrand.test/v/v1");
    assert_eq!(t.parse_short_link(link), Some(video));
    assert_eq!(t.parse_short_link("https://alummahnow.link/v/v1".into()), None);
    let config = |url: &str| TelemetryClientConfig {
        app: TelemetryAppInfo::default(),
        ingest_url: Some(url.into()),
        user_agent: None,
        client_header: None,
        buffer_path: None,
        sample_rate: None,
        max_batch_bytes: None,
    };
    let path = "/api/telemetry/batches";
    assert!(
        TelemetryClient::for_tenant(t.clone(), config(&format!("https://api.testbrand.test{path}"))).is_ok()
    );
    assert!(is_wrong_tenant(TelemetryClient::for_tenant(
        t,
        config(&format!("https://videos.api.alummahnow.net{path}"))
    )));
}
