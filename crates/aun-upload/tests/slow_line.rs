//! Uploads over lines that are slow, break, stall or go away.
//!
//! Time runs [`SCALE`] times faster than in life and the line is as much faster, so every share
//! (bytes sent for each byte of the file, how much one break costs) is the same as in life.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aun_api::{ApiClient, ApiConfig, RetryPolicy};
use aun_common::Error;
use aun_common::platform::{Connectivity, NetworkState, SystemClock};
use aun_upload::{
    UploadConfig, UploadEngine, UploadListener, UploadManifest, UploadRequest, UploadState, WaitingFor,
};
use support::{Fault, Host};

const SCALE: u64 = 20;
const KIB: usize = 1024;

/// Seconds of life, as the tests run them.
fn life(secs: f64) -> Duration {
    Duration::from_secs_f64(secs / SCALE as f64)
}

/// Bits per second of life, as bytes per second in the tests.
fn kbit(n: u64) -> u64 {
    n * 1000 / 8 * SCALE
}

/// Tokens the test hands out: `None` means signed out.
struct Tokens {
    now: Mutex<Option<String>>,
    next: Mutex<Option<String>>,
    refreshes: AtomicUsize,
}

impl Tokens {
    fn new(now: &str) -> Arc<Self> {
        Arc::new(Self {
            now: Mutex::new(Some(now.into())),
            next: Mutex::new(None),
            refreshes: AtomicUsize::new(0),
        })
    }
}

#[async_trait::async_trait]
impl aun_api::AuthProvider for Tokens {
    async fn access_token(&self) -> Option<String> {
        self.now.lock().unwrap().clone()
    }
    async fn refresh(&self) -> aun_common::Result<Option<String>> {
        self.refreshes.fetch_add(1, Ordering::SeqCst);
        let next = self.next.lock().unwrap().take();
        *self.now.lock().unwrap() = next.clone();
        Ok(next)
    }
}

fn api(url: &str, tokens: Arc<Tokens>) -> ApiClient {
    let mut c = ApiConfig::new(url);
    c.timeout = life(30.0); // the apps' own
    c.retry = RetryPolicy::none();
    ApiClient::new(c).unwrap().with_auth(tokens)
}

fn cfg() -> UploadConfig {
    UploadConfig {
        retry_base: life(2.0),
        max_wait: life(300.0),
        piece_time: life(10.0),
        stall_after: life(45.0),
        last_answer_after: life(180.0),
        request_timeout: life(60.0),
        slow_below: 250_000 * SCALE,
        tell_slow_after: life(60.0),
        ..Default::default()
    }
}

struct Net(AtomicBool);
impl Connectivity for Net {
    fn current(&self) -> NetworkState {
        NetworkState {
            online: self.0.load(Ordering::SeqCst),
            metered: false,
        }
    }
}

#[derive(Default)]
struct Seen {
    sent: Mutex<Vec<u64>>,
    states: Mutex<Vec<UploadState>>,
}
impl UploadListener for Seen {
    fn on_progress(&self, _: &str, sent: u64, _: u64) {
        self.sent.lock().unwrap().push(sent);
    }
    fn on_state(&self, _: &str, state: UploadState, _: Option<&Error>) {
        self.states.lock().unwrap().push(state);
    }
}

struct Rig {
    host: Arc<Host>,
    engine: UploadEngine,
    net: Arc<Net>,
    tokens: Arc<Tokens>,
    seen: Arc<Seen>,
    dir: tempfile::TempDir,
}

fn content(len: usize) -> Vec<u8> {
    let mut x = 0x9E37_79B9_7F4A_7C15_u64;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

impl Rig {
    async fn new(host: Arc<Host>, cfg: UploadConfig) -> Self {
        let url = host.serve().await;
        Self::at(&url, host, cfg)
    }

    fn at(url: &str, host: Arc<Host>, cfg: UploadConfig) -> Self {
        let tokens = Tokens::new("tok");
        let net = Arc::new(Net(AtomicBool::new(true)));
        let dir = tempfile::tempdir().unwrap();
        let engine = Self::open(url, dir.path(), &tokens, &net, cfg);
        let seen = Arc::new(Seen::default());
        engine.add_listener(seen.clone());
        Self {
            host,
            engine,
            net,
            tokens,
            seen,
            dir,
        }
    }

    fn open(
        url: &str,
        dir: &std::path::Path,
        tokens: &Arc<Tokens>,
        net: &Arc<Net>,
        cfg: UploadConfig,
    ) -> UploadEngine {
        UploadEngine::open_with(
            api(url, tokens.clone()),
            dir.join("q"),
            "u1",
            cfg,
            net.clone(),
            Arc::new(SystemClock),
        )
        .unwrap()
    }

    fn add(&self, name: &str, len: usize) -> String {
        let file = self.dir.path().join(name);
        std::fs::write(&file, content(len)).unwrap();
        self.engine
            .enqueue(UploadRequest {
                file_path: file.to_string_lossy().into_owned(),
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
            })
            .unwrap()
    }

    fn get(&self, id: &str) -> UploadManifest {
        self.engine.get(id).unwrap().unwrap()
    }

    async fn until(&self, what: &str, within: Duration, mut ok: impl FnMut() -> bool) {
        let end = Instant::now() + within;
        while !ok() {
            assert!(
                Instant::now() < end,
                "{what} never came: {:?}, host has {} bytes",
                self.engine.list().unwrap(),
                self.host.len()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn done(&self, id: &str, within: Duration) {
        self.until("the end", within, || {
            let m = self.get(id);
            assert_ne!(m.state, UploadState::Failed, "{:?}", m.last_error);
            m.state == UploadState::Done
        })
        .await;
    }

    fn check_stored(&self, len: usize) {
        assert!(
            *self.host.stored.lock().unwrap() == content(len),
            "stored bytes differ"
        );
        assert_eq!(self.host.creates.load(Ordering::SeqCst), 1, "one upload");
        let sent = self.seen.sent.lock().unwrap();
        assert!(
            sent.windows(2).all(|w| w[0] <= w[1]),
            "the number went back: {sent:?}"
        );
    }

    fn report(&self, line: &str, len: usize, took: Duration) -> f64 {
        let crossed = self.host.crossed.load(Ordering::SeqCst);
        let share = crossed as f64 / len as f64;
        println!(
            "MEASURED {line}: file {len} bytes, crossed {crossed} ({share:.3} of the file), {} breaks, {} pieces, {:.1} s (life: {:.0} s)",
            self.host.breaks.load(Ordering::SeqCst),
            self.host.pieces.lock().unwrap().len(),
            took.as_secs_f64(),
            took.as_secs_f64() * SCALE as f64,
        );
        share
    }

    /// Cuts the line again and again, each time after `secs` of life (a fixed series between the bounds).
    fn cut_every(&self, from: f64, to: f64) -> tokio::task::JoinHandle<()> {
        let host = self.host.clone();
        tokio::spawn(async move {
            for n in 1..=u32::MAX {
                let part = f64::from(n * 7 % 10) / 9.0;
                tokio::time::sleep(life(from + (to - from) * part)).await;
                host.cut();
            }
        })
    }
}

// --- What today's engine gets wrong ---

/// The server hands a file over after its last byte and answers only then. On a good line that is no dead
/// connection, and no slow line either: the next upload begins with the pieces this one ended with.
#[tokio::test(flavor = "multi_thread")]
async fn late_answer_to_the_last_byte_is_waited_for_and_not_measured() {
    let host = Host::new(false, kbit(8000), life(0.1));
    host.hand_over_ms
        .store(life(100.0).as_millis() as u64, Ordering::SeqCst);
    let rig = Rig::new(host, cfg()).await;
    let len = 16 * 1024 * KIB;
    let id = rig.add("a.mp4", len);
    rig.engine.start();
    rig.done(&id, Duration::from_secs(40)).await;
    rig.check_stored(len);
    let crossed = rig.host.crossed.load(Ordering::SeqCst);
    assert_eq!(crossed, len as u64, "every byte is sent once");
    assert!(!rig.engine.progress(&id).slow);

    let first = std::mem::take(&mut *rig.host.pieces.lock().unwrap());
    let id = rig.add("b.mp4", len);
    rig.done(&id, Duration::from_secs(40)).await;
    let next = rig.host.pieces.lock().unwrap()[0];
    let full = *first.iter().max().unwrap();
    assert!(next > full / 2, "the next begins with {next} after {first:?}");
}

/// On a slow line silence after the last byte stays what it was: given up after `stall_after`.
#[tokio::test(flavor = "multi_thread")]
async fn silence_after_the_last_byte_on_a_slow_line_is_a_dead_connection() {
    let host = Host::new(false, kbit(1000), life(0.1));
    let late = life(150.0);
    host.hand_over_ms.store(late.as_millis() as u64, Ordering::SeqCst);
    let rig = Rig::new(host, cfg()).await;
    let len = 2 * 1024 * KIB;
    let id = rig.add("a.mp4", len);
    rig.engine.start();
    rig.done(&id, Duration::from_secs(40)).await;
    rig.check_stored(len);
    let crossed = rig.host.crossed.load(Ordering::SeqCst);
    assert!(crossed > len as u64, "the last piece was not sent again");
}

/// A piece takes as long as the line needs: no limit on the whole request ends one that moves.
#[tokio::test(flavor = "multi_thread")]
async fn very_slow_line_uploads_without_a_break() {
    let host = Host::new(false, kbit(64), life(0.8));
    let rig = Rig::new(host, cfg()).await;
    let len = 700 * KIB;
    let start = Instant::now();
    let id = rig.add("a.mp4", len);
    rig.engine.start();
    rig.done(&id, Duration::from_secs(40)).await;
    let share = rig.report("very slow (64 kbit/s, 800 ms)", len, start.elapsed());
    rig.check_stored(len);
    assert!(
        share < 1.001,
        "nothing is sent twice on a line that does not break: {share}"
    );
}

/// Many more breaks than there are tries: bytes that arrive set the count back.
#[tokio::test(flavor = "multi_thread")]
async fn slow_and_broken_line_uploads_with_todays_server_and_the_new_one() {
    for keeps_partial in [true, false] {
        let host = Host::new(keeps_partial, kbit(128), life(0.6));
        let rig = Rig::new(host, cfg()).await;
        let len = 5 * 1024 * KIB;
        let start = Instant::now();
        let id = rig.add("a.mp4", len);
        rig.engine.start();
        let cuts = rig.cut_every(20.0, 90.0);
        rig.done(&id, Duration::from_secs(60)).await;
        cuts.abort();
        let server = if keeps_partial {
            "new server"
        } else {
            "today's server"
        };
        let share = rig.report(&format!("slow and broken, {server}"), len, start.elapsed());
        rig.check_stored(len);
        assert!(rig.host.breaks.load(Ordering::SeqCst) > 4);
        // Also when the server drops the piece a break falls into
        assert!(share <= 1.15, "sent {share} times the file, {server}");
    }
}

/// The app is closed and opened again: the pieces stay small, and each does not need a connection of its own.
#[tokio::test(flavor = "multi_thread")]
async fn what_was_learned_about_the_line_outlives_the_app() {
    let host = Host::new(false, kbit(256), life(0.6));
    let url = host.serve().await;
    let rig = Rig::at(&url, host.clone(), cfg());
    let len = 6 * 1024 * KIB;
    let id = rig.add("a.mp4", len);
    rig.engine.start();
    let cuts = rig.cut_every(10.0, 20.0);
    rig.until("a third", Duration::from_secs(60), || host.len() > len as u64 / 3)
        .await;
    cuts.abort();
    rig.engine.shutdown();
    let Rig {
        engine,
        dir,
        tokens,
        net,
        seen,
        ..
    } = rig;
    drop(engine);

    let (pieces, connections) = (
        host.pieces.lock().unwrap().len(),
        host.connections.load(Ordering::SeqCst),
    );
    let engine = Rig::open(&url, dir.path(), &tokens, &net, cfg());
    engine.add_listener(seen.clone());
    let rig = Rig {
        host,
        engine,
        net,
        tokens,
        seen,
        dir,
    };
    rig.engine.start();
    rig.until("more pieces", Duration::from_secs(30), || {
        rig.host.pieces.lock().unwrap().len() >= pieces + 4
    })
    .await;
    let sizes = rig.host.pieces.lock().unwrap()[pieces..pieces + 3].to_vec();
    assert!(sizes.iter().all(|s| *s <= 128 * 1024), "{sizes:?}");
    rig.done(&id, Duration::from_secs(60)).await;
    let opened = rig.host.connections.load(Ordering::SeqCst) - connections;
    assert!(opened <= 2, "{opened} connections");
    rig.check_stored(len);
}

/// 60 s with a line, 120 s without, and the system says nothing about it.
#[tokio::test(flavor = "multi_thread")]
async fn line_that_comes_and_goes() {
    let host = Host::new(true, kbit(1000), life(0.2));
    let rig = Rig::new(host.clone(), cfg()).await;
    let len = 16 * 1024 * KIB;
    let start = Instant::now();
    let id = rig.add("a.mp4", len);
    rig.engine.start();
    let line = tokio::spawn(async move {
        loop {
            tokio::time::sleep(life(60.0)).await;
            host.set_down(true);
            tokio::time::sleep(life(120.0)).await;
            host.set_down(false);
        }
    });
    rig.done(&id, Duration::from_secs(90)).await;
    line.abort();
    let share = rig.report(
        "comes and goes (1 Mbit/s, 60 s on, 120 s off)",
        len,
        start.elapsed(),
    );
    rig.check_stored(len);
    assert!(share <= 1.15, "{share}");
}

/// The server is down for longer than every try there is; then it goes on from the saved place.
#[tokio::test(flavor = "multi_thread")]
async fn no_try_is_the_last_while_the_line_or_the_server_is_down() {
    let host = Host::new(true, kbit(2000), Duration::ZERO);
    let mut c = cfg();
    c.retry_base = Duration::from_millis(2);
    c.max_wait = Duration::from_millis(100);
    c.max_attempts = 2;
    let rig = Rig::new(host, c).await;
    let len = 1500 * KIB;
    let id = rig.add("a.mp4", len);
    rig.engine.start();
    rig.until("a first piece", Duration::from_secs(10), || {
        rig.host.len() > 300_000
    })
    .await;
    rig.host.set_down(true);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_ne!(rig.get(&id).state, UploadState::Failed);
    for status in [500, 502, 503, 504, 408, 423, 429] {
        rig.host.fault("HEAD", "tus", Fault::Status(status));
    }
    rig.host.set_down(false);
    // 429 without Retry-After waits a minute; the system says the line is back
    let end = Instant::now() + Duration::from_secs(20);
    while rig.get(&id).state != UploadState::Done {
        assert_ne!(
            rig.get(&id).state,
            UploadState::Failed,
            "{:?}",
            rig.get(&id).last_error
        );
        if rig.host.faults.lock().unwrap().is_empty() && rig.get(&id).not_before_ms > 0 {
            rig.engine.pause(&id).unwrap();
            rig.engine.resume(&id).unwrap();
        }
        assert!(Instant::now() < end, "{:?}", rig.get(&id));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    rig.check_stored(len);
}

/// The connection stays open but nothing goes through it any more: it is replaced.
#[tokio::test(flavor = "multi_thread")]
async fn dead_connection_that_stays_open_is_replaced() {
    let host = Host::new(true, kbit(500), life(0.1));
    let rig = Rig::new(host, cfg()).await;
    let len = 3 * 1024 * KIB;
    let id = rig.add("a.mp4", len);
    rig.engine.start();
    rig.until("a first piece", Duration::from_secs(10), || {
        rig.host.len() > 400_000
    })
    .await;
    rig.host.go_deaf();
    let before = rig.host.connections.load(Ordering::SeqCst);
    rig.done(&id, Duration::from_secs(30)).await;
    assert!(rig.host.connections.load(Ordering::SeqCst) > before);
    rig.check_stored(len);
}

/// The token ends twice in one run: each time a new one is fetched.
#[tokio::test(flavor = "multi_thread")]
async fn token_that_ends_twice_during_an_upload() {
    let host = Host::new(true, kbit(1000), Duration::ZERO);
    *host.token.lock().unwrap() = "tok".into();
    let mut c = cfg();
    c.chunk_size = Some(256 * KIB as u64); // each token ends between two pieces of its own
    let rig = Rig::new(host, c).await;
    let len = 4 * 1024 * KIB;
    let id = rig.add("a.mp4", len);
    rig.engine.start();
    for (at, token) in [(500_000, "tok2"), (2_500_000, "tok3")] {
        rig.until("the next part", Duration::from_secs(20), || rig.host.len() > at)
            .await;
        *rig.tokens.next.lock().unwrap() = Some(token.into());
        *rig.host.token.lock().unwrap() = token.into();
    }
    rig.done(&id, Duration::from_secs(30)).await;
    assert_eq!(rig.tokens.refreshes.load(Ordering::SeqCst), 2);
    rig.check_stored(len);
}

/// Every answer that can get lost gets lost once; there is one video and one upload.
#[tokio::test(flavor = "multi_thread")]
async fn lost_answers_make_no_second_upload_and_no_failure() {
    let host = Host::new(true, kbit(4000), Duration::ZERO);
    host.fault("POST", "initiate", Fault::LoseAnswer);
    host.fault("POST", "/tus", Fault::LoseAnswer);
    host.fault("PATCH", "/tus", Fault::LoseAnswer);
    host.fault("POST", "complete", Fault::LoseAnswer);
    host.fault("POST", "complete", Fault::Status(503));
    let rig = Rig::new(host, cfg()).await;
    let len = 900 * KIB;
    let id = rig.add("a.mp4", len);
    rig.engine.start();
    rig.done(&id, Duration::from_secs(20)).await;
    assert!(rig.host.faults.lock().unwrap().is_empty());
    rig.check_stored(len);
}

/// The answer to the last piece is lost and the server has closed the upload meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn lost_answer_to_the_last_piece_is_not_a_failure() {
    let host = Host::new(true, 0, Duration::ZERO);
    host.fault("PATCH", "/tus", Fault::LoseAnswer);
    host.fault("HEAD", "/tus", Fault::Status(404));
    let rig = Rig::new(host, cfg()).await;
    let len = 100 * KIB;
    let id = rig.add("a.mp4", len);
    rig.engine.start();
    rig.done(&id, Duration::from_secs(20)).await;
    assert_eq!(rig.host.completes.load(Ordering::SeqCst), 1);
    rig.check_stored(len);
}

// --- What the engine does beside not failing ---

/// Another account is chosen and the first one again at once, while the answer to a request of the
/// first engine is still out: the queue opens, and what that answer says is not lost.
#[tokio::test(flavor = "multi_thread")]
async fn reopened_at_once_while_an_answer_is_out() {
    for state in [UploadState::Initiating, UploadState::Completing] {
        let host = Host::new(true, 0, Duration::from_millis(700));
        let url = host.serve().await;
        let rig = Rig::at(&url, host, cfg());
        let len = 100 * KIB;
        let id = rig.add("a.mp4", len);
        rig.engine.start();
        rig.until("the request", Duration::from_secs(20), || {
            rig.get(&id).state == state
        })
        .await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let old = rig.engine.clone();
        old.shutdown();
        let engine = Rig::open(&url, rig.dir.path(), &rig.tokens, &rig.net, cfg());
        let seen = Arc::new(Seen::default());
        engine.add_listener(seen.clone());
        let rig = Rig { engine, seen, ..rig };
        assert_eq!(rig.engine.list().unwrap().len(), 1);
        rig.engine.start();
        // Shutting the old one down again does not touch the new one
        old.shutdown();
        // Still one engine at a time
        let second = UploadEngine::open(
            api(&url, rig.tokens.clone()),
            rig.dir.path().join("q"),
            "u1",
            cfg(),
        );
        assert!(matches!(second, Err(Error::Conflict { .. })));
        old.stopped().await;
        assert!(rig.get(&id).video_id.is_some(), "the late answer is kept");
        rig.done(&id, Duration::from_secs(20)).await;
        // The state is saved a moment before the app is told
        rig.until("the news", Duration::from_secs(5), || {
            rig.seen.states.lock().unwrap().contains(&UploadState::Done)
        })
        .await;
        assert_eq!(rig.host.initiates.load(Ordering::SeqCst), 1);
        assert_eq!(rig.host.completes.load(Ordering::SeqCst), 1);
        rig.check_stored(len);
    }
}

/// Opened again and again while it sends: every time at once, and always the same upload.
#[tokio::test(flavor = "multi_thread")]
async fn reopened_many_times_while_it_sends() {
    let host = Host::new(true, kbit(8000), Duration::from_millis(5));
    let url = host.serve().await;
    let mut rig = Rig::at(&url, host, cfg());
    let len = 2 * 1024 * KIB;
    let id = rig.add("a.mp4", len);
    for turn in 0..30 {
        rig.engine.start();
        tokio::time::sleep(Duration::from_millis(turn * 3)).await;
        rig.engine.shutdown();
        rig.engine = Rig::open(&url, rig.dir.path(), &rig.tokens, &rig.net, cfg());
    }
    rig.engine.start();
    rig.done(&id, Duration::from_secs(30)).await;
    assert_eq!(rig.host.initiates.load(Ordering::SeqCst), 1);
    assert_eq!(rig.host.completes.load(Ordering::SeqCst), 1);
    rig.check_stored(len);
    // Once it is shut down and idle, the store is free for another process
    rig.engine.shutdown();
    rig.engine.stopped().await;
    let lock = std::fs::read_dir(rig.dir.path().join("q"))
        .unwrap()
        .map(|f| f.unwrap().path())
        .find(|f| f.extension().is_some_and(|e| e == "lock"))
        .unwrap();
    aun_common::lock::StoreLock::acquire(lock).unwrap();
}

/// The app is closed by the system in the middle and opened again: the same upload goes on.
#[tokio::test(flavor = "multi_thread")]
async fn killed_and_reopened_goes_on_from_the_saved_place() {
    let host = Host::new(true, kbit(1000), Duration::ZERO);
    let rig = Rig::new(host, cfg()).await;
    let len = 3 * 1024 * KIB;
    let id = rig.add("a.mp4", len);
    rig.engine.start();
    rig.until("half", Duration::from_secs(20), || rig.host.len() > 1_500_000)
        .await;
    rig.engine.shutdown();
    rig.host.cut();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let url = rig.get(&id).upload_url.unwrap();
    let base = url.split("/api/").next().unwrap();
    let engine = Rig::open(base, rig.dir.path(), &rig.tokens, &rig.net, cfg());
    engine.start();
    let rig = Rig { engine, ..rig };
    rig.done(&id, Duration::from_secs(20)).await;
    assert_eq!(rig.host.initiates.load(Ordering::SeqCst), 1);
    assert_eq!(
        rig.host.crossed.load(Ordering::SeqCst),
        len as u64,
        "nothing twice"
    );
    rig.check_stored(len);
}

/// An upload that 0.4.0-rc.27 left in the middle, in a wait after its seventh try.
#[tokio::test(flavor = "multi_thread")]
async fn upload_of_the_version_before_goes_on() {
    let host = Host::new(false, 0, Duration::ZERO);
    let url = host.serve().await;
    let len = 900 * KIB;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.mp4");
    std::fs::write(&file, content(len)).unwrap();
    *host.stored.lock().unwrap() = content(300 * KIB);
    host.size.store(len as u64, Ordering::SeqCst);
    host.creates.store(1, Ordering::SeqCst);
    let (size, mtime) = aun_upload::file_identity(&file).unwrap();
    let old = serde_json::json!({
        "id": "up-1", "account_id": "u1",
        "request": {"file_path": file, "title": "t", "description": null, "mime_type": "video/mp4",
            "channel_id": "ch1", "is_public": true, "tags": null, "category": null},
        "state": "Queued", "source": {"source_kind": "path"}, "file_size": size, "file_mtime_ms": mtime,
        "sha256": "ab", "video_id": "v1", "tus_session_id": "s1",
        "target": {"Proxy": {"endpoint": format!("{url}/api/videos/tus")}},
        "upload_url": format!("{url}/api/videos/tus/up1"), "offset": 300 * KIB, "bytes_accepted": true,
        "chunk_size": 67_108_864, "attempts": 7, "last_error": "network error: timeout",
        "last_error_kind": "network", "last_error_code": null, "created_at_ms": 1, "updated_at_ms": 2,
        "not_before_ms": i64::MAX / 2
    });
    std::fs::create_dir_all(dir.path().join("q")).unwrap();
    std::fs::write(dir.path().join("q/up-1.json"), old.to_string()).unwrap();
    let tokens = Tokens::new("tok");
    let net = Arc::new(Net(AtomicBool::new(true)));
    let engine = Rig::open(&url, dir.path(), &tokens, &net, cfg());
    engine.start();
    let rig = Rig {
        host,
        engine,
        net,
        tokens,
        seen: Arc::default(),
        dir,
    };
    rig.done("up-1", Duration::from_secs(20)).await;
    assert_eq!(rig.host.initiates.load(Ordering::SeqCst), 0);
    rig.check_stored(len);
}

/// The system says there is no internet: it waits, says so, and goes on at once when it is back.
#[tokio::test(flavor = "multi_thread")]
async fn offline_waits_and_goes_on_at_once() {
    let host = Host::new(true, kbit(1000), Duration::ZERO);
    let mut c = cfg();
    c.retry_base = Duration::from_secs(600); // a wait it must not sit out
    c.max_wait = Duration::from_secs(600);
    let rig = Rig::new(host, c).await;
    let len = 3 * 1024 * KIB;
    let id = rig.add("a.mp4", len);
    rig.engine.start();
    rig.until("a part", Duration::from_secs(20), || rig.host.len() > 600_000)
        .await;
    rig.host.set_down(true);
    rig.net.0.store(false, Ordering::SeqCst);
    rig.until("the wait", Duration::from_secs(5), || {
        rig.get(&id).state == UploadState::Waiting
    })
    .await;
    let m = rig.get(&id);
    assert_eq!(m.waiting_for, Some(WaitingFor::Internet));
    assert!(m.offset > 0);
    assert!(
        rig.seen.states.lock().unwrap().contains(&UploadState::Waiting),
        "the app is told"
    );
    rig.host.set_down(false);
    rig.net.0.store(true, Ordering::SeqCst);
    rig.done(&id, Duration::from_secs(20)).await;
    rig.check_stored(len);
}

/// Wi-Fi to mobile data: the piece on the old connection is not waited for.
#[tokio::test(flavor = "multi_thread")]
async fn network_change_goes_on_at_once_on_new_connections() {
    let host = Host::new(true, kbit(1000), Duration::ZERO);
    let mut c = cfg();
    c.stall_after = Duration::from_secs(600);
    let rig = Rig::new(host, c).await;
    let len = 2 * 1024 * KIB;
    let id = rig.add("a.mp4", len);
    rig.engine.start();
    rig.until("a part", Duration::from_secs(20), || rig.host.len() > 600_000)
        .await;
    rig.host.go_deaf();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let before = rig.host.len();
    rig.engine.network_changed();
    rig.until("more bytes", Duration::from_secs(5), || {
        rig.host.len() > before + 100_000
    })
    .await;
    rig.done(&id, Duration::from_secs(20)).await;
    rig.check_stored(len);
}

/// Pausing does not wait for a dead connection.
#[tokio::test(flavor = "multi_thread")]
async fn pause_ends_a_dead_piece_at_once() {
    let host = Host::new(true, kbit(1000), Duration::ZERO);
    let mut c = cfg();
    c.stall_after = Duration::from_secs(600);
    let rig = Rig::new(host, c).await;
    let id = rig.add("a.mp4", 2 * 1024 * KIB);
    rig.engine.start();
    rig.until("a part", Duration::from_secs(20), || rig.host.len() > 600_000)
        .await;
    rig.host.go_deaf();
    rig.engine.pause(&id).unwrap();
    rig.engine.shutdown();
    // The run let go of the store
    let url = rig.get(&id).upload_url.unwrap();
    let base = url.split("/api/").next().unwrap().to_owned();
    rig.until("the free store", Duration::from_secs(5), || {
        UploadEngine::open(
            api(&base, rig.tokens.clone()),
            rig.dir.path().join("q"),
            "u1",
            cfg(),
        )
        .is_ok()
    })
    .await;
    assert_eq!(rig.get(&id).state, UploadState::Paused);
}

/// Three videos: one after the other on a slow line, together on a good one.
#[tokio::test(flavor = "multi_thread")]
async fn slow_line_takes_one_upload_at_a_time() {
    for (rate, together) in [(kbit(300), false), (12_000_000, true)] {
        let host = Host::new(true, rate, Duration::from_millis(2));
        let mut c = cfg();
        c.compute_checksum = false;
        c.tell_slow_after = Duration::ZERO;
        if together {
            c.slow_below = 250_000;
        }
        let rig = Rig::new(host, c).await;
        let len = if together { 24 * 1024 * KIB } else { 700 * KIB };
        let ids: Vec<_> = ["a.mp4", "b.mp4", "c.mp4"].map(|n| rig.add(n, len)).into();
        rig.engine.start();
        // The stand-in host holds one file, so only the first can end; the others show whether they ran
        rig.until("the first", Duration::from_secs(40), || {
            rig.get(&ids[0]).state == UploadState::Done || rig.host.most_receiving.load(Ordering::SeqCst) > 1
        })
        .await;
        let most = rig.host.most_receiving.load(Ordering::SeqCst);
        assert_eq!(most > 1, together, "{most} at once");
        assert_eq!(rig.engine.progress(&ids[0]).slow, !together);
        rig.engine.shutdown();
    }
}

/// Signed out in the middle: it waits for the person and goes on after the sign-in.
#[tokio::test(flavor = "multi_thread")]
async fn signed_out_waits_and_goes_on_after_the_sign_in() {
    let host = Host::new(true, kbit(1000), Duration::ZERO);
    *host.token.lock().unwrap() = "tok".into();
    let rig = Rig::new(host, cfg()).await;
    let len = 2 * 1024 * KIB;
    let id = rig.add("a.mp4", len);
    rig.engine.start();
    rig.until("a part", Duration::from_secs(20), || rig.host.len() > 600_000)
        .await;
    *rig.host.token.lock().unwrap() = "tok2".into();
    rig.until("the wait", Duration::from_secs(20), || {
        rig.get(&id).waiting_for == Some(WaitingFor::SignIn)
    })
    .await;
    assert_eq!(rig.get(&id).state, UploadState::Waiting);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(rig.get(&id).waiting_for, Some(WaitingFor::SignIn));
    *rig.tokens.now.lock().unwrap() = Some("tok2".into());
    rig.engine.poke();
    rig.done(&id, Duration::from_secs(20)).await;
    rig.check_stored(len);
}

/// The server finds a gap and names a lower offset: at once, only at the next piece, in the middle of a piece, and
/// after the app was closed. More often than there are tries; the same upload goes on and nothing is said.
#[tokio::test(flavor = "multi_thread")]
async fn lower_offset_of_the_server_goes_on_from_there() {
    let host = Host::new(true, kbit(600), Duration::ZERO);
    let mut c = cfg();
    c.max_attempts = 1;
    c.chunk_size = Some(256 * 1024);
    let rig = Rig::new(host, c.clone()).await;
    let len = 4 * 1024 * KIB;
    let id = rig.add("a.mp4", len);
    let clean = |rig: &Rig| {
        let m = rig.get(&id);
        assert_eq!((m.last_error, m.refusals), (None, 0));
        let states = rig.seen.states.lock().unwrap();
        assert!(
            !states.contains(&UploadState::Failed) && !states.contains(&UploadState::Waiting),
            "{states:?}"
        );
    };
    rig.engine.start();
    let past = |rig: &Rig, bytes: u64| rig.get(&id).offset > bytes;
    rig.until("a part", Duration::from_secs(20), || past(&rig, 1_200_000))
        .await;
    let url = rig.get(&id).upload_url;
    // How often the server was heard to have just this much
    let told = |bytes: usize| {
        let sent = rig.seen.sent.lock().unwrap();
        sent.iter().filter(|s| **s == bytes as u64).count()
    };
    for kept in [900_000, 700_000, 500_000] {
        for fault in [Some(Fault::Gap(kept)), Some(Fault::HiddenGap(kept)), None] {
            let before = told(kept);
            match fault {
                Some(fault) => rig.host.fault("PATCH", "/tus", fault),
                None => rig.host.lose_after(kept),
            }
            rig.until("the lower offset", Duration::from_secs(20), || {
                told(kept) > before
            })
            .await;
            rig.until("more", Duration::from_secs(20), || past(&rig, 1_000_000))
                .await;
        }
    }
    clean(&rig);

    rig.engine.shutdown();
    tokio::time::sleep(Duration::from_millis(200)).await;
    rig.host.lose_after(300_000);
    let base = url.as_deref().unwrap().split("/api/").next().unwrap();
    let engine = Rig::open(base, rig.dir.path(), &rig.tokens, &rig.net, c);
    engine.add_listener(rig.seen.clone());
    engine.start();
    let rig = Rig { engine, ..rig };
    rig.done(&id, Duration::from_secs(40)).await;
    clean(&rig);
    assert_eq!(rig.get(&id).upload_url, url, "the same address");
    assert!(
        *rig.host.stored.lock().unwrap() == content(len),
        "stored bytes differ"
    );
    assert_eq!(rig.host.creates.load(Ordering::SeqCst), 1);
    assert_eq!(rig.host.initiates.load(Ordering::SeqCst), 1);
}

/// One 404 for an upload the server still names and has: it goes on, nothing starts again.
#[tokio::test(flavor = "multi_thread")]
async fn upload_that_is_there_after_all_does_not_start_again() {
    let host = Host::new(true, kbit(600), Duration::ZERO);
    let mut c = cfg();
    c.chunk_size = Some(256 * 1024);
    let rig = Rig::new(host, c).await;
    let len = 2 * 1024 * KIB;
    let id = rig.add("a.mp4", len);
    rig.engine.start();
    rig.until("a part", Duration::from_secs(20), || rig.get(&id).offset > 0)
        .await;
    rig.host.fault("PATCH", "/tus", Fault::Status(404));
    rig.done(&id, Duration::from_secs(20)).await;
    assert_eq!(rig.host.resumes.load(Ordering::SeqCst), 1);
    rig.check_stored(len);
}

/// The last day to finish comes with the upload, moves, and goes when nothing will be removed.
#[tokio::test(flavor = "multi_thread")]
async fn last_day_to_finish_is_the_newest_the_server_named() {
    let host = Host::new(true, kbit(300), Duration::ZERO);
    *host.finish_by.lock().unwrap() = Some("2027-01-11");
    let mut c = cfg();
    c.chunk_size = Some(256 * 1024);
    c.finish_by_check = Duration::from_millis(100);
    let rig = Rig::new(host, c.clone()).await;
    let len = 2 * 1024 * KIB;
    let id = rig.add("a.mp4", len);
    assert_eq!(rig.get(&id).finish_by, None);
    rig.engine.start();
    let day = |rig: &Rig| rig.get(&id).finish_by;
    rig.until("a part", Duration::from_secs(20), || rig.get(&id).offset > 0)
        .await;
    assert_eq!(day(&rig).as_deref(), Some("2027-01-11"));
    *rig.host.finish_by.lock().unwrap() = Some("2027-01-12");
    rig.until("the next day", Duration::from_secs(20), || {
        day(&rig).as_deref() == Some("2027-01-12")
    })
    .await;

    // Also while it rests, and in the app opened again
    rig.engine.pause(&id).unwrap();
    rig.engine.shutdown();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let url = rig.get(&id).upload_url.unwrap();
    let base = url.split("/api/").next().unwrap();
    let engine = Rig::open(base, rig.dir.path(), &rig.tokens, &rig.net, c);
    let rig = Rig { engine, ..rig };
    assert_eq!(day(&rig).as_deref(), Some("2027-01-12"), "saved");
    *rig.host.finish_by.lock().unwrap() = None;
    rig.engine.start();
    rig.until("no day", Duration::from_secs(20), || day(&rig).is_none())
        .await;
    assert_eq!(rig.get(&id).state, UploadState::Paused);

    // A server that does not answer changes nothing and stops nothing
    for _ in 0..50 {
        rig.host.fault("GET", "/upload-status", Fault::Status(500));
    }
    *rig.host.finish_by.lock().unwrap() = Some("2027-01-13");
    rig.engine.resume(&id).unwrap();
    rig.done(&id, Duration::from_secs(20)).await;
    assert_eq!(day(&rig), None, "a finished upload has no last day");
    rig.check_stored(len);
}

/// A 409 that asking for the offset does not explain ends after `max_attempts`, without hammering.
#[tokio::test(flavor = "multi_thread")]
async fn refusal_that_stays_ends_the_upload() {
    let host = Host::new(true, 0, Duration::ZERO);
    for _ in 0..200 {
        host.fault("PATCH", "/tus", Fault::Status(409));
    }
    let mut c = cfg();
    c.max_attempts = 2;
    c.retry_base = Duration::from_millis(20);
    let rig = Rig::new(host, c).await;
    let id = rig.add("a.mp4", 600 * KIB);
    // The stand-in host stores the bytes and then refuses: keep it at the start
    let host = rig.host.clone();
    let reset = tokio::spawn(async move {
        loop {
            host.stored.lock().unwrap().clear();
            tokio::time::sleep(Duration::from_micros(200)).await;
        }
    });
    rig.engine.start();
    rig.until("the end", Duration::from_secs(20), || {
        rig.get(&id).state == UploadState::Failed
    })
    .await;
    reset.abort();
    assert_eq!(rig.get(&id).last_error_kind.as_deref(), Some("conflict"));
    let heads = rig.host.heads.load(Ordering::SeqCst);
    assert!(heads < 20, "{heads} questions");
}

/// The file is gone in the middle: it says so, and goes on from the saved place with the same video.
#[tokio::test(flavor = "multi_thread")]
async fn file_that_is_gone_can_be_chosen_again() {
    let host = Host::new(true, kbit(1000), Duration::ZERO);
    let rig = Rig::new(host, cfg()).await;
    let len = 2 * 1024 * KIB;
    let id = rig.add("a.mp4", len);
    rig.engine.start();
    rig.until("a part", Duration::from_secs(20), || rig.get(&id).offset > 0)
        .await;
    rig.engine.pause(&id).unwrap();
    std::fs::remove_file(rig.dir.path().join("a.mp4")).unwrap();
    rig.engine.resume(&id).unwrap();
    rig.until("the failure", Duration::from_secs(5), || {
        rig.get(&id).state == UploadState::Failed
    })
    .await;
    assert_eq!(rig.get(&id).last_error_code.as_deref(), Some("source_missing"));

    let other = rig.dir.path().join("other.mp4");
    std::fs::write(&other, vec![7; len]).unwrap();
    let refused = rig
        .engine
        .choose_file(&id, &other.to_string_lossy())
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Some("source_changed"));
    assert_eq!(rig.get(&id).state, UploadState::Failed);

    let again = rig.dir.path().join("again.mp4");
    std::fs::write(&again, content(len)).unwrap();
    rig.engine
        .choose_file(&id, &again.to_string_lossy())
        .await
        .unwrap();
    rig.done(&id, Duration::from_secs(20)).await;
    rig.check_stored(len);
    assert_eq!(
        rig.host.crossed.load(Ordering::SeqCst),
        len as u64,
        "nothing twice"
    );
}

/// The state tells how long it takes, once it can be told, and that the line is slow.
#[tokio::test(flavor = "multi_thread")]
async fn slow_upload_tells_the_time_left() {
    tells_the_time_left(life(0.1)).await;
}

/// The first answers take long: that is not the line's speed.
#[tokio::test(flavor = "multi_thread")]
async fn slow_start_does_not_change_the_time_left() {
    tells_the_time_left(life(12.0)).await;
}

/// `first`: how long each answer takes until the first piece is there.
async fn tells_the_time_left(first: Duration) {
    let host = Host::new(true, kbit(500), first);
    let rig = Rig::new(host, cfg()).await;
    let len = 6 * 1024 * KIB;
    let id = rig.add("a.mp4", len);
    assert_eq!(rig.engine.progress(&id), Default::default());
    rig.engine.start();
    let mut seen = vec![];
    rig.until("the end", Duration::from_secs(40), || {
        if rig.get(&id).offset > 0 {
            let usual = life(0.1).as_millis() as u64;
            rig.host.delay_ms.store(usual, Ordering::SeqCst);
        }
        if let Some(left) = rig.engine.progress(&id).time_left {
            let real = (len as u64 - rig.host.len()) as f64 / kbit(500) as f64;
            seen.push((left.as_secs_f64(), real));
        }
        rig.get(&id).state == UploadState::Done
    })
    .await;
    assert!(rig.engine.progress(&id).slow);
    // The state is saved a moment before the time goes
    rig.until("no time left", Duration::from_secs(5), || {
        rig.engine.progress(&id).time_left.is_none()
    })
    .await;
    let half = seen[seen.len() / 2];
    assert!(
        (half.0 - half.1).abs() < 1.5,
        "says {} s, takes {} s",
        half.0,
        half.1
    );
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Break {
    /// The system says there is no internet.
    Offline,
    /// The connection stays open and nothing moves on it.
    Dead,
    /// The app is closed and opened again.
    AppClosed,
}

#[tokio::test(flavor = "multi_thread")]
async fn time_without_internet_does_not_change_the_time_left() {
    tells_the_time_left_after(Break::Offline).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn dead_connection_does_not_change_the_time_left() {
    tells_the_time_left_after(Break::Dead).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn closed_app_does_not_change_the_time_left() {
    tells_the_time_left_after(Break::AppClosed).await;
}

async fn tells_the_time_left_after(what: Break) {
    let host = Host::new(true, kbit(500), life(0.1));
    let url = host.serve().await;
    let mut rig = Rig::at(&url, host, cfg());
    let len = 8 * 1024 * KIB;
    let id = rig.add("a.mp4", len);
    rig.engine.start();
    rig.until("a part", Duration::from_secs(20), || rig.host.len() > 2_000_000)
        .await;
    let away = life(80.0);
    match what {
        Break::Offline => {
            rig.host.set_down(true);
            rig.net.0.store(false, Ordering::SeqCst);
            tokio::time::sleep(away).await;
            rig.host.set_down(false);
            rig.net.0.store(true, Ordering::SeqCst);
        }
        Break::Dead => rig.host.go_deaf(), // it finds out by itself, after `stall_after`
        Break::AppClosed => {
            rig.engine.shutdown();
            rig.host.cut();
            tokio::time::sleep(away).await;
            rig.engine = Rig::open(&url, rig.dir.path(), &rig.tokens, &rig.net, cfg());
            rig.engine.start();
        }
    }
    let asked = rig.host.heads.load(Ordering::SeqCst);
    let before = rig.get(&id).offset;
    // What is told once pieces arrive again
    let mut seen = vec![];
    rig.until("the end", Duration::from_secs(40), || {
        let m = rig.get(&id);
        let back = what != Break::Dead || rig.host.heads.load(Ordering::SeqCst) > asked;
        if back
            && m.offset > before
            && let Some(left) = rig.engine.progress(&id).time_left
        {
            let real = (len as u64 - rig.host.len()) as f64 / kbit(500) as f64;
            seen.push((left.as_secs_f64(), real));
        }
        m.state == UploadState::Done
    })
    .await;
    let half = seen[seen.len() / 2];
    assert!(
        (half.0 - half.1).abs() < 1.5,
        "{what:?}: says {} s, takes {} s",
        half.0,
        half.1
    );
}

/// 50 Mbit/s in real time: small first pieces cost next to nothing.
#[tokio::test(flavor = "multi_thread")]
async fn good_line_is_not_slower() {
    let host = Host::new(true, 6_250_000, Duration::from_millis(40));
    let c = UploadConfig {
        compute_checksum: false, // the line is measured, not the disk
        ..Default::default()
    };
    let rig = Rig::new(host, c).await;
    let len = 48 * 1024 * KIB;
    let id = rig.add("a.mp4", len);
    let start = Instant::now();
    rig.engine.start();
    rig.done(&id, Duration::from_secs(40)).await;
    let took = start.elapsed();
    let pieces = rig.host.pieces.lock().unwrap().clone();
    println!(
        "MEASURED good (50 Mbit/s, 40 ms), real time: file {len} bytes, pieces {pieces:?}, {:.2} s",
        took.as_secs_f64()
    );
    assert!(pieces.len() <= 4, "{pieces:?}");
    rig.check_stored(len);
}

/// Through the platform's own test proxy (`scripts/slow-line/slow-line.mjs` in AlUmmahNow), which is
/// not ours: `SLOW_LINE=<that file> cargo test -p aun-upload --test slow_line -- --ignored --nocapture`.
/// `SLOW_LINE_SCALE=1 SLOW_LINE_MB=30` runs it in real time; with `SLOW_LINE_DROPS=1` the server keeps nothing
/// of a piece whose connection broke.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs node and the proxy"]
async fn through_the_platforms_slow_line_proxy() {
    use std::io::BufRead;
    let proxy = std::env::var("SLOW_LINE").expect("SLOW_LINE names the proxy's file");
    let number = |name: &str, or: f64| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(or)
    };
    let scale = number("SLOW_LINE_SCALE", SCALE as f64);
    let len = (number("SLOW_LINE_MB", 3.0) * 1024.0 * 1024.0) as usize;
    let secs = |s: f64| Duration::from_secs_f64(s / scale);
    let runs = [
        ("very-slow", "reset"),
        ("slow-broken", "reset"),
        ("slow-broken", "silent"),
        ("cut after 5 to 20 s", "reset"),
        ("comes-and-goes", "reset"),
        ("comes-and-goes", "silent"),
        ("good", "reset"),
    ];
    let proxy = &proxy;
    futures_util::future::join_all(runs.map(|(line, cut)| async move {
        let often = line.starts_with("cut");
        let named = if often { "slow-broken" } else { line };
        let len = match line {
            "very-slow" => len / 4,
            "comes-and-goes" => len * 3,
            _ => len,
        };
        let host = Host::new(std::env::var_os("SLOW_LINE_DROPS").is_none(), 0, Duration::ZERO);
        let target = host.serve().await;
        let mut child = std::process::Command::new("node")
            .args([proxy.as_str(), "--line", named, "--cut-mode", cut])
            .args(often.then_some(["--cut", "5-20"]).iter().flatten())
            .arg("--target")
            .arg(target.trim_start_matches("http://"))
            .args(["--scale", &scale.to_string()])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        let ready: serde_json::Value = serde_json::from_str(&ready).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (tokens, net) = (Tokens::new("tok"), Arc::new(Net(AtomicBool::new(true))));
        let c = UploadConfig {
            retry_base: secs(2.0),
            max_wait: secs(300.0),
            piece_time: secs(10.0),
            stall_after: secs(45.0),
            last_answer_after: secs(180.0),
            request_timeout: secs(60.0),
            slow_below: (250_000.0 * scale) as u64,
            tell_slow_after: secs(60.0),
            ..Default::default()
        };
        let engine = Rig::open(ready["url"].as_str().unwrap(), dir.path(), &tokens, &net, c);
        let seen = Arc::new(Seen::default());
        engine.add_listener(seen.clone());
        let rig = Rig {
            host,
            engine,
            net,
            tokens,
            seen,
            dir,
        };
        let start = Instant::now();
        let id = rig.add("a.mp4", len);
        rig.engine.start();
        rig.done(&id, secs(7200.0)).await;
        let took = start.elapsed().as_secs_f64();
        let control = ApiClient::new(ApiConfig::new(ready["control"].as_str().unwrap())).unwrap();
        let stats = control
            .execute_text(aun_api::client::RequestSpec::new(
                "GET".parse().unwrap(),
                "/stats".into(),
                "stats",
            ))
            .await
            .unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        let stats: serde_json::Value = serde_json::from_str(&stats).unwrap();
        let share = stats["up"].as_f64().unwrap() / len as f64;
        println!(
            "MEASURED proxy {line}, {cut}: file {len} bytes, up {} ({share:.3}), {} cuts, {} pieces, {took:.1} s (life: {:.0} s)",
            stats["up"],
            stats["cuts"],
            rig.host.pieces.lock().unwrap().len(),
            took * scale,
        );
        rig.check_stored(len);
        assert!(share <= if often { 1.3 } else { 1.15 }, "{line}, {cut}: {share}");
    }))
    .await;
}
