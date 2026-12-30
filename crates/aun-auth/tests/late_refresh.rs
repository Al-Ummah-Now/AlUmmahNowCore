//! A refresh that ends after something else happened to the account: the newest state stays.
//! The server holds its answer to the refresh until the test lets it go, so the order is certain.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use aun_auth::{AuthEvent, AuthListener, AuthManager, LoginPrompt, OAuthClient, OAuthConfig};
use aun_common::Result;
use aun_common::platform::{ManualClock, MemorySecureStorage, SecureStorage};
use base64::Engine;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

const SOON: Duration = Duration::from_secs(20);

/// How the server answers the refresh.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Refresh {
    Refused,
    Succeeds,
}
const BOTH: [Refresh; 2] = [Refresh::Refused, Refresh::Succeeds];

#[derive(Default)]
struct Events(Mutex<Vec<AuthEvent>>);
impl AuthListener for Events {
    fn on_event(&self, e: AuthEvent) {
        self.0.lock().unwrap().push(e);
    }
}
impl Events {
    fn asked_to_sign_in(&self) -> bool {
        let events = self.0.lock().unwrap();
        events
            .iter()
            .any(|e| matches!(e, AuthEvent::ReauthRequired { .. }))
    }
}

struct Server {
    uri: String,
    /// A permit for each refresh that has arrived.
    arrived: Arc<Semaphore>,
    /// A permit lets one refresh be answered.
    go: Arc<Semaphore>,
}

impl Server {
    async fn start(refresh: Refresh) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = Self {
            uri: format!("http://{}", listener.local_addr().unwrap()),
            arrived: Arc::new(Semaphore::new(0)),
            go: Arc::new(Semaphore::new(0)),
        };
        let (arrived, go) = (server.arrived.clone(), server.go.clone());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(answer(stream, refresh, arrived.clone(), go.clone()));
            }
        });
        server
    }
}

/// `code=<user>-<n>` signs `<user>` in with `at-<user>-<n>`; a refresh gives `at-refreshed`.
async fn answer(mut stream: TcpStream, refresh: Refresh, arrived: Arc<Semaphore>, go: Arc<Semaphore>) {
    let mut request = Vec::new();
    let form = loop {
        let mut piece = [0; 4096];
        let n = stream.read(&mut piece).await.unwrap();
        if n == 0 {
            return;
        }
        request.extend_from_slice(&piece[..n]);
        let text = String::from_utf8_lossy(&request).into_owned();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length = head.lines().find_map(|l| {
                let (name, value) = l.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            });
            if body.len() >= length.unwrap_or(0) {
                break body.to_owned();
            }
        }
    };
    let (status, body) = if form.contains("grant_type=refresh_token") {
        arrived.add_permits(1);
        go.acquire().await.unwrap().forget();
        match refresh {
            Refresh::Refused => ("400 Bad Request", json!({"error": "invalid_grant"})),
            Refresh::Succeeds => ("200 OK", tokens("u1", "refreshed")),
        }
    } else {
        let code = form.split('&').find_map(|p| p.strip_prefix("code=")).unwrap();
        ("200 OK", tokens(code.split('-').next().unwrap(), code))
    };
    let body = body.to_string();
    let head = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all((head + &body).as_bytes()).await.unwrap();
}

fn tokens(user: &str, name: &str) -> serde_json::Value {
    let e = |v: String| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v);
    let id = json!({"sub": user, "email": format!("{user}@example.com"), "auth_time": 1000});
    json!({
        "access_token": format!("at-{name}"), "refresh_token": format!("rt-{name}"), "token_type": "bearer",
        "expires_in": 3600, "id_token": format!("{}.{}.sig", e(json!({"alg": "ES256"}).to_string()), e(id.to_string())),
    })
}

struct Fixture {
    manager: Arc<AuthManager>,
    events: Arc<Events>,
    server: Server,
}

impl Fixture {
    /// `u1` is signed in with `at-u1-1`.
    async fn new(refresh: Refresh, storage: Arc<dyn SecureStorage>) -> Self {
        let server = Server::start(refresh).await;
        let config = OAuthConfig {
            issuer: server.uri.clone(),
            authorization_endpoint: format!("{}/authorize", server.uri),
            token_endpoint: format!("{}/token", server.uri),
            device_authorization_endpoint: None,
            revocation_endpoint: None,
            client_id: "viewer-mobile".into(),
            redirect_uri: "alummahnow://auth/callback".into(),
            scopes: vec!["openid".into()],
            install_id: None,
        };
        let http = aun_api::http_client(&aun_api::ApiConfig::new("http://localhost")).unwrap();
        let clock = Arc::new(ManualClock::new(1_000_000));
        let manager = Arc::new(AuthManager::with_clock(
            OAuthClient::new(config, http),
            storage,
            clock,
        ));
        let events = Arc::new(Events::default());
        manager.add_listener(events.clone());
        let f = Self {
            manager,
            events,
            server,
        };
        f.sign_in("u1-1", LoginPrompt::Default).await;
        f
    }

    /// Never waits for a refresh that is under way.
    async fn sign_in(&self, code: &str, prompt: LoginPrompt) {
        let attempt = self.manager.begin_login_with_prompt(prompt).unwrap();
        let redirect = format!("alummahnow://auth/callback?code={code}&state={}", attempt.state);
        tokio::time::timeout(SOON, self.manager.complete_login(&redirect))
            .await
            .expect("the sign-in waited for the refresh")
            .unwrap();
    }

    /// Starts a refresh of `u1`; it has reached the server when this returns.
    async fn start_refresh(&self) -> JoinHandle<Option<String>> {
        let m = self.manager.clone();
        let task = tokio::spawn(async move { m.token_for_account("u1", true).await.unwrap() });
        let arrived = tokio::time::timeout(SOON, self.server.arrived.acquire()).await;
        arrived.unwrap().unwrap().forget();
        task
    }

    /// Lets the server answer, and returns what the refresh gave its caller.
    async fn finish_refresh(&self, task: JoinHandle<Option<String>>) -> Option<String> {
        self.server.go.add_permits(1);
        tokio::time::timeout(SOON, task).await.unwrap().unwrap()
    }

    async fn saved(&self, user: &str) -> Option<String> {
        self.manager.token_for_account(user, false).await.unwrap()
    }
}

fn memory() -> Arc<dyn SecureStorage> {
    Arc::new(MemorySecureStorage::new())
}

#[tokio::test]
async fn a_refusal_after_a_new_sign_in_changes_nothing() {
    let f = Fixture::new(Refresh::Refused, memory()).await;
    let refreshing = f.start_refresh().await;
    f.sign_in("u1-2", LoginPrompt::Default).await;
    let got = f.finish_refresh(refreshing).await;
    assert!(!f.manager.active_account().unwrap().unwrap().needs_reauth);
    assert!(!f.events.asked_to_sign_in());
    assert_eq!(f.saved("u1").await.as_deref(), Some("at-u1-2"));
    assert_eq!(
        got.as_deref(),
        Some("at-u1-2"),
        "the caller gets the new sign-in's token"
    );
}

#[tokio::test]
async fn a_success_after_a_new_sign_in_does_not_replace_it() {
    let f = Fixture::new(Refresh::Succeeds, memory()).await;
    let refreshing = f.start_refresh().await;
    f.sign_in("u1-2", LoginPrompt::Default).await;
    let got = f.finish_refresh(refreshing).await;
    assert_eq!(f.saved("u1").await.as_deref(), Some("at-u1-2"));
    assert_eq!(
        got.as_deref(),
        Some("at-u1-2"),
        "the caller gets the new sign-in's token"
    );
    let refresh_token = f.manager.sign_out_taking_refresh_token("u1").unwrap();
    assert_eq!(refresh_token.as_deref(), Some("rt-u1-2"));
}

#[tokio::test]
async fn a_step_up_does_not_wait_for_a_refresh_and_stays() {
    for refresh in BOTH {
        let f = Fixture::new(refresh, memory()).await;
        let refreshing = f.start_refresh().await;
        f.sign_in("u1-2", LoginPrompt::StepUp { max_age_seconds: 900 })
            .await;
        let got = f.finish_refresh(refreshing).await;
        assert!(!f.events.asked_to_sign_in(), "{refresh:?}");
        assert_eq!(f.saved("u1").await.as_deref(), Some("at-u1-2"), "{refresh:?}");
        assert_eq!(got.as_deref(), Some("at-u1-2"), "{refresh:?}");
    }
}

#[tokio::test]
async fn an_account_signed_out_during_the_refresh_does_not_come_back() {
    for refresh in BOTH {
        let f = Fixture::new(refresh, memory()).await;
        let refreshing = f.start_refresh().await;
        f.manager.sign_out("u1").unwrap();
        assert_eq!(f.finish_refresh(refreshing).await, None, "{refresh:?}");
        assert!(f.manager.accounts().unwrap().is_empty(), "{refresh:?}");
        assert_eq!(f.manager.active_account().unwrap(), None, "{refresh:?}");
        assert!(!f.events.asked_to_sign_in(), "{refresh:?}");
    }
}

#[tokio::test]
async fn signed_out_and_in_again_during_the_refresh_keeps_the_new_sign_in() {
    for refresh in BOTH {
        let f = Fixture::new(refresh, memory()).await;
        let refreshing = f.start_refresh().await;
        f.manager.sign_out("u1").unwrap();
        f.sign_in("u1-2", LoginPrompt::Default).await;
        f.finish_refresh(refreshing).await;
        assert!(!f.events.asked_to_sign_in(), "{refresh:?}");
        assert_eq!(f.saved("u1").await.as_deref(), Some("at-u1-2"), "{refresh:?}");
    }
}

#[tokio::test]
async fn with_nothing_in_between_the_refresh_is_saved_or_marks_the_account() {
    let f = Fixture::new(Refresh::Succeeds, memory()).await;
    let refreshing = f.start_refresh().await;
    assert_eq!(
        f.finish_refresh(refreshing).await.as_deref(),
        Some("at-refreshed")
    );
    assert_eq!(f.saved("u1").await.as_deref(), Some("at-refreshed"));
    assert!(!f.events.asked_to_sign_in());

    let f = Fixture::new(Refresh::Refused, memory()).await;
    let refreshing = f.start_refresh().await;
    assert_eq!(f.finish_refresh(refreshing).await, None);
    assert!(f.manager.active_account().unwrap().unwrap().needs_reauth);
    assert!(f.events.asked_to_sign_in());
    assert_eq!(f.saved("u1").await, None);
}

#[tokio::test]
async fn switching_accounts_or_channels_during_the_refresh_keeps_both() {
    let f = Fixture::new(Refresh::Succeeds, memory()).await;
    let refreshing = f.start_refresh().await;
    f.manager.set_active_channel(Some("ch2".into())).unwrap();
    f.sign_in("u2-1", LoginPrompt::Login).await;
    f.finish_refresh(refreshing).await;
    assert_eq!(f.manager.active_account().unwrap().unwrap().user_id, "u2");
    assert_eq!(f.saved("u1").await.as_deref(), Some("at-refreshed"));
    assert_eq!(f.saved("u2").await.as_deref(), Some("at-u2-1"));
    let u1 = f.manager.switch_account("u1").unwrap();
    assert_eq!(
        u1.active_channel_id.as_deref(),
        Some("ch2"),
        "the channel chosen meanwhile"
    );
}

/// Storage in which one read of `u1` on a chosen thread stops after it has its value.
#[derive(Default)]
struct SlowRead {
    inner: MemorySecureStorage,
    armed: AtomicBool,
    /// (the read has its value, it may go on)
    state: Mutex<(bool, bool)>,
    changed: Condvar,
}

impl SlowRead {
    fn wait_until(&self, done: impl Fn(&(bool, bool)) -> bool) {
        let state = self.state.lock().unwrap();
        let (state, timeout) = self
            .changed
            .wait_timeout_while(state, SOON, |s| !done(s))
            .unwrap();
        drop(state);
        assert!(!timeout.timed_out());
    }
    fn update(&self, change: impl Fn(&mut (bool, bool))) {
        change(&mut self.state.lock().unwrap());
        self.changed.notify_all();
    }
}

impl SecureStorage for SlowRead {
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let value = self.inner.get(key)?;
        let chosen = std::thread::current().name() == Some("slow");
        if chosen && key.ends_with("/account/u1") && self.armed.swap(false, Ordering::SeqCst) {
            self.update(|s| s.0 = true);
            self.wait_until(|s| s.1);
        }
        Ok(value)
    }
    fn set(&self, key: &str, value: &[u8]) -> Result<()> {
        self.inner.set(key, value)
    }
    fn delete(&self, key: &str) -> Result<()> {
        self.inner.delete(key)
    }
    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        self.inner.list(prefix)
    }
}

/// Choosing an account or a channel reads the record, changes it and writes it back. Refreshed
/// tokens saved between its read and its write must stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_choice_does_not_put_the_old_tokens_back() {
    type Choice = fn(&AuthManager);
    let choices: [(&str, Choice); 2] = [
        ("account", |m| drop(m.switch_account("u1").unwrap())),
        ("channel", |m| m.set_active_channel(Some("ch2".into())).unwrap()),
    ];
    for (name, choose) in choices {
        let storage = Arc::new(SlowRead::default());
        let f = Fixture::new(Refresh::Succeeds, storage.clone()).await;
        let refreshing = f.start_refresh().await;
        storage.armed.store(true, Ordering::SeqCst);
        let m = f.manager.clone();
        let choosing = std::thread::Builder::new()
            .name("slow".into())
            .spawn(move || choose(&m))
            .unwrap();
        storage.wait_until(|s| s.0);
        // The refresh ends now, or as soon as the choice is written
        f.server.go.add_permits(1);
        // No tokio timer here: the refresh may hold up the worker that runs the timers
        let started = std::time::Instant::now();
        while !refreshing.is_finished() && started.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(Duration::from_millis(10));
        }
        storage.update(|s| s.1 = true);
        choosing.join().unwrap();
        tokio::time::timeout(SOON, refreshing).await.unwrap().unwrap();
        assert_eq!(f.saved("u1").await.as_deref(), Some("at-refreshed"), "{name}");
    }
}
