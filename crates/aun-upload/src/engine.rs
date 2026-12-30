//! The upload engine: a persistent, prioritised queue of resumable TUS uploads with bounded
//! parallelism, a shared bandwidth cap, Wi-Fi-only mode and restart recovery.
//!
//! Rate limits (api-videos, prod): upload *sessions* are limited (15/min, 20/h, 50/day, 5
//! concurrent); TUS create + complete share a looser bucket; HEAD/PATCH are unlimited. So the
//! engine initiates a session only right before uploading it, persists the session immediately
//! and never re-initiates to retry: retries resume the same session with HEAD + PATCH.
//!
//! Slow and broken lines: a piece takes about [`UploadConfig::piece_time`] to send, whatever the
//! speed, so a break costs little. Trouble with the line or the server never ends an upload: it waits,
//! longer each time up to [`UploadConfig::max_wait`], and goes on from the offset the server names.
//! On a slow line one upload runs at a time.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use aun_api::ApiClient;
use aun_common::lock::StoreLock;
use aun_common::platform::{AlwaysOnline, Clock, Connectivity, SystemClock};
use aun_common::{Error, Result};
use tokio_util::sync::CancellationToken;
use unicode_normalization::UnicodeNormalization;

use crate::fingerprint::ends_hash;
use crate::line::{Line, MAX_PIECE, MIN_PIECE, TimeLeft};
use crate::source::{PIECE, UploadSource, UploadSourceOpener, read_piece, sha256_source};
use crate::store::{
    ManifestStore, SOURCE_CHANGED, UploadManifest, UploadRequest, UploadSourceKind, UploadState, WaitingFor,
    file_identity, name_of, sha256_file,
};
use crate::throttle::Throttle;
use crate::tus::{TusClient, TusTarget};

/// Prod allows 5 concurrent upload sessions per user.
pub const MAX_PARALLEL: usize = 5;
/// Waits before each new upload while the host keeps losing uploads it accepted no byte of, in
/// halves of `retry_base` (0, 1, 3 and 8 s by default). Its length is the number of recoveries.
const LOST_UPLOAD_WAITS: [u32; 4] = [0, 1, 3, 8];
/// Waits after the first breaks in a row, in halves of `retry_base` (0, 1 and 4 s by default). The
/// upload keeps its place and its state meanwhile: most breaks are over at once. After them it waits
/// as `Waiting` and lets go of its place.
const QUICK_WAITS: [u32; 3] = [0, 1, 4];
/// How often a wait looks at the network, and a piece under way at whether anything moved.
const NETWORK_CHECK: Duration = Duration::from_millis(100);
/// How often the queue is looked at when nothing wakes it.
const SCHEDULE_CHECK: Duration = Duration::from_millis(500);
/// No limit on a whole piece: `stall_after` ends one that stands still.
const PIECE_TIMEOUT: Duration = Duration::from_secs(24 * 3600);

#[derive(Debug, Clone)]
pub struct UploadConfig {
    /// Uploads running at once (1..=5).
    pub max_parallel: usize,
    /// Overrides the server's recommended chunk size, which is the biggest piece sent at once.
    pub chunk_size: Option<u64>,
    pub bandwidth_bytes_per_sec: Option<u64>,
    /// Hold uploads while the network is metered.
    pub wifi_only: bool,
    /// Refusals in a row that waiting does not explain (a 404 or 409 that stays) before an upload is
    /// marked `Failed`. Trouble with the line, a busy server and rate limiting never count.
    pub max_attempts: u32,
    /// Hash files before upload (duplicate detection, integrity).
    pub compute_checksum: bool,
    /// Defaults to `<api base>/api/videos/tus`.
    pub tus_endpoint: Option<String>,
    /// Base retry backoff.
    pub retry_base: Duration,
    /// The longest wait between two tries.
    pub max_wait: Duration,
    /// How long sending one piece should take: about what a break costs.
    pub piece_time: Duration,
    /// A connection on which nothing moved for this long is given up and replaced. A small piece on a
    /// very slow line gets more.
    pub stall_after: Duration,
    /// After the last byte of a file the server hands the whole file over, and answers only then: up to a
    /// minute and more. On a good line that wait is not a dead connection before this long.
    pub last_answer_after: Duration,
    /// Limit for the small requests around the pieces.
    pub request_timeout: Duration,
    /// Below this many bytes per second the line counts as slow: one upload runs at a time.
    pub slow_below: u64,
    /// The person is told that the line is slow after this much slow sending, and no more after as
    /// much on a good line ([`UploadProgress::slow`]).
    pub tell_slow_after: Duration,
    /// How often the server is asked for the last day to finish an upload.
    pub finish_by_check: Duration,
}

impl Default for UploadConfig {
    fn default() -> Self {
        Self {
            max_parallel: 3,
            chunk_size: None,
            bandwidth_bytes_per_sec: None,
            wifi_only: false,
            max_attempts: 8,
            compute_checksum: true,
            tus_endpoint: None,
            retry_base: Duration::from_secs(2),
            max_wait: Duration::from_secs(300),
            piece_time: Duration::from_secs(10),
            stall_after: Duration::from_secs(45),
            last_answer_after: Duration::from_secs(180),
            request_timeout: Duration::from_secs(60),
            slow_below: 250_000, // 2 Mbit/s
            tell_slow_after: Duration::from_secs(60),
            finish_by_check: Duration::from_secs(3600),
        }
    }
}

/// How an upload is getting on, next to its manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UploadProgress {
    /// The internet has been slow for about a minute of sending; stays until it was good for as long.
    pub slow: bool,
    /// Steady enough to show; `None` while it cannot be told.
    pub time_left: Option<Duration>,
}

/// Upload events for the UI (called from worker threads).
pub trait UploadListener: Send + Sync {
    /// `sent` bytes are with the server. Bytes on their way do not count.
    fn on_progress(&self, id: &str, sent: u64, total: u64);
    /// Also called again with the same state when its details change (the line became slow, or what
    /// it waits for).
    fn on_state(&self, id: &str, state: UploadState, error: Option<&Error>);
}

/// The connections in use. Replaced as a whole when one broke or stood still.
#[derive(Clone)]
struct Link {
    api: ApiClient,
    tus: TusClient,
}

impl Link {
    fn new(api: &ApiClient, cfg: &UploadConfig) -> Result<Self> {
        let api = api.with_new_connections(cfg.request_timeout, cfg.request_timeout / 2)?;
        let tus = TusClient::new(api.http().clone());
        Ok(Self { api, tus })
    }
}

struct Inner {
    link: Mutex<Link>,
    line: Mutex<Line>,
    left: Mutex<HashMap<String, TimeLeft>>,
    /// When to ask for each upload's last day again; an upload that is not here is asked for now.
    ask_finish_by: Mutex<HashMap<String, tokio::time::Instant>>,
    asking_finish_by: AtomicBool,
    /// Cancelled and replaced when the device moves to another network.
    network: Mutex<CancellationToken>,
    /// The network allowed uploading when it was last looked at.
    could_run: AtomicBool,
    queue: Arc<Queue>,
    account_id: String,
    cfg: Mutex<UploadConfig>,
    throttle: Arc<Throttle>,
    connectivity: Arc<dyn Connectivity>,
    clock: Arc<dyn Clock>,
    source_opener: Mutex<Option<Arc<dyn UploadSourceOpener>>>,
    /// How many transfers of this engine have not ended.
    runs: tokio::sync::watch::Sender<usize>,
    listeners: Arc<Mutex<Vec<Arc<dyn UploadListener>>>>,
    wake: tokio::sync::Notify,
    started: AtomicBool,
    shutdown: CancellationToken,
}

/// The uploads of one account in one folder. An engine that was shut down may still wait for the answer to a
/// request; the app can open the next engine meanwhile. Both then work on the same queue, so what the answer
/// says is kept, no upload runs twice and the manifests have one writer.
struct Queue {
    store: ManifestStore,
    /// Held while an engine is open, so a second process cannot resume this account's uploads at the same
    /// time. Released when the queue is dropped, or once the newest engine is shut down and no transfer
    /// is left.
    store_lock: Mutex<Option<StoreLock>>,
    /// Locked before `uploads` where both are needed.
    running: Mutex<HashMap<String, CancellationToken>>,
    uploads: Mutex<BTreeMap<String, UploadManifest>>,
    /// The newest engine. Changed with `running` locked.
    engine: Mutex<Weak<Inner>>,
}

/// The queues of this process, by the path of their lock.
static QUEUES: Mutex<BTreeMap<PathBuf, Weak<Queue>>> = Mutex::new(BTreeMap::new());

impl Queue {
    /// The engine that works on it now; none once that was shut down or dropped.
    fn engine(&self) -> Option<Arc<Inner>> {
        let engine = self.engine.lock().ok()?.upgrade()?;
        (!engine.shutdown.is_cancelled()).then_some(engine)
    }

    /// Lets another process open the store. Called with `running` locked.
    fn release_if_idle(&self, running: &HashMap<String, CancellationToken>) {
        if running.is_empty()
            && self.engine().is_none()
            && let Ok(mut l) = self.store_lock.lock()
        {
            l.take();
        }
    }

    /// Whether the next engine can go on with it: transfers of one that was shut down have not ended.
    fn is_left(&self, lock_path: &Path) -> bool {
        self.engine().is_none()
            && self.store_lock.lock().is_ok_and(|l| l.is_some())
            // Gone when the app deleted the account's folder: that queue is over
            && lock_path.exists()
    }
}

/// The engine. Cheap to clone.
#[derive(Clone)]
pub struct UploadEngine {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for UploadEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UploadEngine")
            .field("account_id", &self.inner.account_id)
            .finish()
    }
}

fn lock<T>(m: &Mutex<T>) -> Result<std::sync::MutexGuard<'_, T>> {
    m.lock()
        .map_err(|_| Error::Internal("upload engine lock poisoned".into()))
}

fn new_id(now: i64) -> String {
    use std::sync::atomic::AtomicU64;
    static SEQ: AtomicU64 = AtomicU64::new(0);
    format!(
        "up-{now:x}-{:x}-{:x}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

impl UploadEngine {
    /// Opens the engine for `account_id`, loading that account's uploads from `store_dir`.
    /// Uploads interrupted mid-flight are re-queued and resume from the server's offset.
    pub fn open(
        api: ApiClient,
        store_dir: impl AsRef<Path>,
        account_id: impl Into<String>,
        cfg: UploadConfig,
    ) -> Result<Self> {
        Self::open_with(
            api,
            store_dir,
            account_id,
            cfg,
            Arc::new(AlwaysOnline),
            Arc::new(SystemClock),
        )
    }

    pub fn open_with(
        api: ApiClient,
        store_dir: impl AsRef<Path>,
        account_id: impl Into<String>,
        mut cfg: UploadConfig,
        connectivity: Arc<dyn Connectivity>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self> {
        let account_id = account_id.into();
        if account_id.is_empty() {
            return Err(Error::invalid_input("upload engine needs an account id".into()));
        }
        if api.account_id().is_some_and(|a| a != account_id) {
            return Err(Error::invalid_input(
                "API client is bound to a different account".into(),
            ));
        }
        cfg.max_parallel = cfg.max_parallel.clamp(1, MAX_PARALLEL);
        let store = ManifestStore::open(store_dir.as_ref())?;
        let link = Link::new(&api, &cfg)?;
        let mut line = Line::new(cfg.piece_time, cfg.slow_below, cfg.tell_slow_after);
        line.remember(store.uptime(&account_id, &api.config().base_url));
        let throttle = Arc::new(Throttle::new(cfg.bandwidth_bytes_per_sec));
        let lock_path = store.lock_path(&account_id);
        let key = std::fs::canonicalize(store_dir.as_ref())?.join(lock_path.file_name().unwrap_or_default());

        // Held to the end: of two that open at once, one gets the queue and the other the conflict
        let mut queues = lock(&QUEUES)?;
        queues.retain(|_, q| q.strong_count() > 0);
        let known = queues.get(&key).and_then(Weak::upgrade);
        let mut left = match &known {
            Some(q) => Some((q, lock(&q.running)?)),
            None => None,
        };
        left.take_if(|(q, _)| !q.is_left(&lock_path));
        let queue = match &left {
            Some((q, _)) => Arc::clone(q),
            None => {
                // Lock before loading: a second engine for the same account and directory (another
                // process, or a second open in this one) would resume the same TUS uploads.
                let store_lock = StoreLock::acquire(lock_path)?;
                let uploads = store.load_all()?.into_iter();
                Arc::new(Queue {
                    store,
                    store_lock: Mutex::new(Some(store_lock)),
                    running: Mutex::default(),
                    uploads: Mutex::new(
                        uploads
                            .filter(|m| m.account_id == account_id)
                            .map(|m| (m.id.clone(), m))
                            .collect(),
                    ),
                    engine: Mutex::default(),
                })
            }
        };
        for m in lock(&queue.uploads)?.values_mut() {
            if matches!(
                m.state,
                UploadState::Hashing
                    | UploadState::Initiating
                    | UploadState::Uploading
                    | UploadState::Completing
                    | UploadState::Waiting
                    | UploadState::Queued
            ) {
                m.state = UploadState::Queued;
                // The app was opened: a wait for the network or the person is over
                if m.waiting_for != Some(WaitingFor::Server) {
                    m.end_wait();
                }
                queue.store.save(m)?;
            }
        }
        let inner = Arc::new(Inner {
            link: Mutex::new(link),
            line: Mutex::new(line),
            left: Mutex::default(),
            ask_finish_by: Mutex::default(),
            asking_finish_by: AtomicBool::new(false),
            network: Mutex::default(),
            could_run: AtomicBool::new(true),
            queue: queue.clone(),
            account_id,
            cfg: Mutex::new(cfg),
            throttle,
            connectivity,
            clock,
            source_opener: Mutex::default(),
            runs: tokio::sync::watch::Sender::new(0),
            listeners: Arc::new(Mutex::new(vec![])),
            wake: tokio::sync::Notify::new(),
            started: AtomicBool::new(false),
            shutdown: CancellationToken::new(),
        });
        *lock(&queue.engine)? = Arc::downgrade(&inner);
        drop(left);
        queues.insert(key, Arc::downgrade(&queue));
        Ok(Self { inner })
    }

    pub fn add_listener(&self, l: Arc<dyn UploadListener>) {
        if let Ok(mut v) = self.inner.listeners.lock() {
            v.push(l);
        }
    }

    /// Register before starting the engine to recover queued streams automatically.
    pub fn register_source_opener(&self, opener: Arc<dyn UploadSourceOpener>) -> Result<()> {
        let previous = lock(&self.inner.source_opener)?.replace(opener);
        drop(previous);
        Ok(())
    }

    /// Queues a file. Returns the upload id.
    pub fn enqueue(&self, request: UploadRequest) -> Result<String> {
        Self::validate_title(&request)?;
        let (size, mtime) = file_identity(Path::new(&request.file_path))?;
        self.enqueue_source(request, UploadSourceKind::Path, size, mtime)
    }

    /// Queues a platform stream. Use the display filename in `request.file_path` for TUS metadata.
    pub fn enqueue_stream(&self, request: UploadRequest, source_id: String) -> Result<String> {
        self.enqueue_stream_with_last_modified(request, source_id, 0)
    }

    /// Queues a platform stream with its last-modified time in Unix milliseconds when available.
    pub fn enqueue_stream_with_last_modified(
        &self,
        request: UploadRequest,
        source_id: String,
        last_modified_ms: i64,
    ) -> Result<String> {
        Self::validate_title(&request)?;
        if source_id.is_empty() {
            return Err(Error::invalid_input("source id is required".into()));
        }
        let stream = self.inner.reopen(&source_id)?;
        let size = stream.size()?;
        let fingerprint = stream.fingerprint()?;
        self.enqueue_source(
            request,
            UploadSourceKind::Stream {
                source_id,
                fingerprint,
            },
            size,
            last_modified_ms.max(0),
        )
    }

    fn validate_title(request: &UploadRequest) -> Result<()> {
        if request.title.trim().is_empty() {
            return Err(Error::invalid_input("title is required".into()));
        }
        if let Some(id) = request.reupload_video_id.as_deref() {
            if id.trim() != id {
                return Err(Error::invalid_input(
                    "reupload video id has surrounding whitespace".into(),
                ));
            }
            // An id that cannot be a path segment of upload/resume/{id} (empty, `.`, `..`)
            aun_api::client::encode_path(id)?;
        }
        Ok(())
    }

    fn enqueue_source(
        &self,
        request: UploadRequest,
        source: UploadSourceKind,
        size: u64,
        mtime: i64,
    ) -> Result<String> {
        if size == 0 {
            return Err(Error::invalid_input("file is empty".into()));
        }
        let now = self.inner.clock.now_ms();
        let m = UploadManifest {
            id: new_id(now),
            account_id: self.inner.account_id.clone(),
            state: UploadState::Queued,
            source,
            file_size: size,
            file_mtime_ms: mtime,
            sha256: None,
            ends_hash: None,
            // A re-upload goes into its existing video: never initiated, its session comes from upload/resume
            video_id: request.reupload_video_id.clone(),
            request,
            tus_session_id: None,
            target: None,
            upload_url: None,
            offset: 0,
            bytes_accepted: false,
            chunk_size: 0,
            min_chunk_size: 0,
            attempts: 0,
            refusals: 0,
            create_sent: false,
            last_piece_sent: false,
            waiting_for: None,
            finish_by: None,
            last_error: None,
            last_error_kind: None,
            last_error_code: None,
            created_at_ms: now,
            updated_at_ms: now,
            not_before_ms: 0,
        };
        self.inner.queue.store.save(&m)?;
        let id = m.id.clone();
        lock(&self.inner.queue.uploads)?.insert(id.clone(), m);
        self.inner.emit_state(&id, UploadState::Queued, None);
        self.inner.wake.notify_one();
        Ok(id)
    }

    /// Every upload of this account, highest priority then oldest first.
    pub fn list(&self) -> Result<Vec<UploadManifest>> {
        let mut v: Vec<_> = lock(&self.inner.queue.uploads)?.values().cloned().collect();
        v.sort_by(|a, b| {
            b.request
                .priority
                .cmp(&a.request.priority)
                .then(a.created_at_ms.cmp(&b.created_at_ms))
        });
        Ok(v)
    }

    pub fn get(&self, id: &str) -> Result<Option<UploadManifest>> {
        Ok(lock(&self.inner.queue.uploads)?.get(id).cloned())
    }

    /// Uploads with the same content hash as `sha256` (duplicate detection for bulk import).
    pub fn find_by_checksum(&self, sha256: &str) -> Result<Vec<UploadManifest>> {
        Ok(lock(&self.inner.queue.uploads)?
            .values()
            .filter(|m| m.sha256.as_deref() == Some(sha256))
            .cloned()
            .collect())
    }

    pub fn pause(&self, id: &str) -> Result<()> {
        if self.inner.stop(id, UploadState::Paused)?.state == UploadState::Paused {
            self.inner.emit_state(id, UploadState::Paused, None);
        }
        Ok(())
    }

    pub fn resume(&self, id: &str) -> Result<()> {
        self.inner.update(id, |m| {
            if m.state == UploadState::Paused {
                m.state = UploadState::Queued;
                m.end_wait();
            }
        })?;
        self.inner.wake.notify_one();
        Ok(())
    }

    /// Re-queues a failed upload (keeps its session, so no new upload session is opened).
    pub fn retry(&self, id: &str) -> Result<()> {
        self.inner.update(id, |m| {
            if m.state == UploadState::Failed {
                m.state = UploadState::Queued;
                m.refusals = 0;
                m.end_wait();
                m.clear_error();
            }
        })?;
        self.inner.wake.notify_one();
        Ok(())
    }

    /// The person chose the file again after it was gone or changed. The same video goes on from the
    /// place the server has; anything else is refused with the code `source_changed`.
    pub async fn choose_file(&self, id: &str, file_path: &str) -> Result<()> {
        let m = self.inner.snapshot(id)?;
        if !matches!(m.state, UploadState::Failed | UploadState::Paused) {
            return Err(Error::invalid_input("the upload does not wait for a file".into()));
        }
        let path = std::path::PathBuf::from(file_path);
        let mtime = blocking(move || {
            let (size, mtime) = file_identity(&path)?;
            let same = size == m.file_size
                && match &m.sha256 {
                    Some(hash) => sha256_file(&path)? == *hash,
                    // Hashed before the first byte goes out, unless that is turned off
                    None if m.upload_url.is_none() && !m.create_sent => true,
                    None => match &m.ends_hash {
                        Some(hash) => ends_hash(&path, size)? == *hash,
                        None => name_of(&path.to_string_lossy()) == m.request.picked_name(),
                    },
                };
            same.then_some(mtime).ok_or_else(OpenSource::changed)
        })
        .await?;
        self.inner.update(id, |m| {
            if !matches!(m.state, UploadState::Failed | UploadState::Paused) {
                return;
            }
            m.source = UploadSourceKind::Path;
            m.request.file_path = file_path.to_owned();
            if m.sha256.is_none() {
                // May be another file: what is known of the last one says nothing about it
                m.request.file_name = None;
                m.ends_hash = None;
            }
            m.file_mtime_ms = mtime;
            m.state = UploadState::Queued;
            m.refusals = 0;
            m.end_wait();
            m.clear_error();
        })?;
        self.inner.emit_state(id, UploadState::Queued, None);
        self.inner.wake.notify_one();
        Ok(())
    }

    /// Cancels: stops the transfer and asks the server to discard the partial upload.
    pub async fn cancel(&self, id: &str) -> Result<()> {
        if self.get(id)?.is_some_and(|m| m.state == UploadState::Cancelled) {
            return Ok(());
        }
        let m = self.inner.stop(id, UploadState::Cancelled)?;
        if m.state == UploadState::Done {
            return Err(Error::invalid_input("the upload already finished".into()));
        }
        if let (Some(target), Some(url)) = (&m.target, &m.upload_url) {
            let link = self.inner.link()?;
            let bearer = link.api.bearer().await;
            if let Err(e) = link.tus.terminate(target, bearer.as_deref(), url).await {
                tracing::debug!(error = %e, "TUS terminate failed (ignored)");
            }
        }
        self.inner.emit_state(id, UploadState::Cancelled, None);
        Ok(())
    }

    /// Forgets a finished, failed or cancelled upload.
    pub fn remove(&self, id: &str) -> Result<()> {
        let mut uploads = lock(&self.inner.queue.uploads)?;
        match uploads.get(id) {
            Some(m) if m.state.is_terminal() => {
                self.inner.queue.store.delete(id)?;
                uploads.remove(id);
                Ok(())
            }
            Some(_) => Err(Error::invalid_input("cancel or finish the upload first".into())),
            None => Err(Error::not_found(format!("upload {id}"))),
        }
    }

    pub fn set_bandwidth_limit(&self, bytes_per_sec: Option<u64>) {
        self.inner.throttle.set_rate(bytes_per_sec);
    }

    pub fn set_wifi_only(&self, wifi_only: bool) {
        if let Ok(mut c) = self.inner.cfg.lock() {
            c.wifi_only = wifi_only;
        }
        self.inner.wake.notify_one();
    }

    pub fn set_max_parallel(&self, n: usize) {
        if let Ok(mut c) = self.inner.cfg.lock() {
            c.max_parallel = n.clamp(1, MAX_PARALLEL);
        }
        self.inner.wake.notify_one();
    }

    /// Whether the line is slow and how long `id` still takes.
    pub fn progress(&self, id: &str) -> UploadProgress {
        UploadProgress {
            slow: self.inner.line.lock().is_ok_and(|l| l.tells_slow()),
            time_left: self
                .inner
                .left
                .lock()
                .ok()
                .and_then(|l| l.get(id)?.left(tokio::time::Instant::now())),
        }
    }

    /// Call when the network is back, the person signed in or the app returns to the foreground:
    /// uploads that wait for one of these try again now.
    pub fn poke(&self) {
        self.inner.end_waits();
        self.inner.wake.notify_one();
    }

    /// Call when the device moved to another network (Wi-Fi to mobile data, another Wi-Fi). Requests
    /// on the old network's connections are given up and go on over the new one at once, instead of
    /// waiting until the old connections turn out to be dead.
    pub fn network_changed(&self) {
        if let Ok(mut line) = self.inner.line.lock() {
            line.forget();
        }
        self.inner.renew_link();
        if let Ok(mut network) = self.inner.network.lock() {
            std::mem::take(&mut *network).cancel();
        }
        self.poke();
    }

    /// Starts the scheduler on the current tokio runtime (idempotent).
    pub fn start(&self) {
        if self.inner.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let inner = self.inner.clone();
        tokio::spawn(async move { inner.schedule_loop().await });
    }

    /// Stops scheduling and interrupts running transfers (they resume on the next start). Returns at
    /// once. The next engine can be opened right away; it starts an upload when this one is done with it.
    pub fn shutdown(&self) {
        self.inner.shutdown.cancel(); // and with it the token of every run
        if let Ok(running) = self.inner.queue.running.lock() {
            self.inner.queue.release_if_idle(&running);
        }
    }

    /// Returns once no request of this engine's transfers is out any more. Call it after `shutdown()`
    /// before something that must not meet a late answer, such as deleting the account.
    pub async fn stopped(&self) {
        // The sender is `self.inner`'s, so it is there
        let _ = self.inner.runs.subscribe().wait_for(|runs| *runs == 0).await;
    }
}

enum TransferError {
    Tus(Error),
    Local(Error),
}

impl From<Error> for TransferError {
    fn from(error: Error) -> Self {
        Self::Local(error)
    }
}

/// How sending a piece ended.
enum Piece {
    /// The offset the server answered.
    Accepted(u64),
    Stopped(Outcome),
}

enum Outcome {
    Done,
    /// Another upload finished the video: there is nothing left to send or to complete.
    DoneElsewhere,
    /// Stopped by pause/cancel/shutdown: state already set.
    Interrupted,
    /// Can't run now (offline / metered with Wi-Fi only).
    Waiting,
    /// The line is slow and another upload goes first.
    Turn,
}

/// What an error means for the upload.
enum Verdict {
    /// It goes on by itself, after this long or the next growing wait.
    Wait(WaitingFor, Option<Duration>),
    /// Nothing explains it: tried a few more times.
    Refused,
    /// The server refuses it for a reason, or the file is gone.
    Stop,
}

/// Trouble of the line or the server that passes. 423 is the server's "ask again" to a HEAD.
fn passes(error: &Error) -> bool {
    error.is_retryable() || matches!(error, Error::Http { status: 423, .. })
}

/// `full` or a little less, so that devices do not all come back at the same moment.
fn spread(full: Duration) -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    full.mul_f64(0.85 + 0.15 * f64::from(nanos % 1000) / 1000.0)
}

/// What the body of a piece last did, for telling a connection that stands still.
struct Moved {
    at: Mutex<tokio::time::Instant>,
    /// We are reading the file or keeping to the person's limit: the line is not to blame.
    ours: AtomicBool,
    /// Every byte was handed over: only the answer is missing.
    handed: AtomicBool,
}

impl Moved {
    fn now(&self, ours: bool) {
        self.ours.store(ours, Ordering::SeqCst);
        if let Ok(mut at) = self.at.lock() {
            *at = tokio::time::Instant::now();
        }
    }

    fn still_for(&self) -> Duration {
        if self.ours.load(Ordering::SeqCst) {
            return Duration::ZERO;
        }
        self.at.lock().map(|at| at.elapsed()).unwrap_or_default()
    }
}

impl Inner {
    fn emit_state(&self, id: &str, state: UploadState, error: Option<&Error>) {
        // A late answer is news for the engine that took over
        let next = self
            .shutdown
            .is_cancelled()
            .then(|| self.queue.engine())
            .flatten();
        let to = next.as_deref().unwrap_or(self);
        let ls = to.listeners.lock().map(|v| v.clone()).unwrap_or_default();
        for l in ls {
            l.on_state(id, state, error);
        }
    }

    fn emit_progress(&self, id: &str, sent: u64, total: u64) {
        let ls = self.listeners.lock().map(|v| v.clone()).unwrap_or_default();
        for l in ls {
            l.on_progress(id, sent, total);
        }
    }

    /// Mutates and persists a manifest; returns the updated copy.
    fn update(&self, id: &str, f: impl FnOnce(&mut UploadManifest)) -> Result<UploadManifest> {
        let mut uploads = lock(&self.queue.uploads)?;
        let m = uploads
            .get_mut(id)
            .ok_or_else(|| Error::not_found(format!("upload {id}")))?;
        m.bytes_accepted |= m.offset > 0; // before `f`: it may reset the offset
        f(m);
        m.bytes_accepted |= m.offset > 0;
        m.updated_at_ms = self.clock.now_ms();
        self.queue.store.save(m)?;
        Ok(m.clone())
    }

    /// The user stops an upload: sets `state` (`Paused` or `Cancelled`) and ends its run as one
    /// step under the uploads lock, so the run cannot change the state in between, not even when
    /// a `resume` follows at once. A finished upload stays as it is; a failed one can be cancelled.
    fn stop(&self, id: &str, state: UploadState) -> Result<UploadManifest> {
        let running = lock(&self.queue.running)?; // before `uploads`, as in `spawn_runnable`
        self.update(id, |m| {
            let failed = m.state == UploadState::Failed && state == UploadState::Cancelled;
            if m.state.is_terminal() && !failed {
                return;
            }
            m.state = state;
            if state == UploadState::Cancelled {
                m.finish_by = None;
            }
            if let Some(t) = running.get(id) {
                t.cancel();
            }
        })
    }

    /// A run changes its own upload: applies `f` under the uploads lock, or returns `None` and
    /// changes nothing when the run was stopped (`cancel`) or the upload is paused or terminal.
    fn advance(
        &self,
        id: &str,
        cancel: &CancellationToken,
        f: impl FnOnce(&mut UploadManifest),
    ) -> Result<Option<UploadManifest>> {
        let mut advanced = false;
        let m = self.update(id, |m| {
            // The token too: after pause and resume the state is `Queued`, for the next run
            if cancel.is_cancelled() || m.state.is_terminal() || m.state == UploadState::Paused {
                return;
            }
            f(m);
            advanced = true;
        })?;
        Ok(advanced.then_some(m))
    }

    /// Moves a run on to `state`. False when it has to stop instead (see `advance`).
    fn set_state(&self, id: &str, cancel: &CancellationToken, state: UploadState) -> Result<bool> {
        let advanced = self
            .advance(id, cancel, |m| {
                m.state = state;
                m.waiting_for = None;
            })?
            .is_some();
        if advanced {
            self.emit_state(id, state, None);
        }
        Ok(advanced)
    }

    /// `set_state` for the steps before the first answer of the server: an upload that waited goes
    /// on showing that until it really goes on.
    fn enter(&self, id: &str, cancel: &CancellationToken, state: UploadState) -> Result<bool> {
        if self.snapshot(id)?.waiting_for.is_some() {
            return Ok(self.advance(id, cancel, |_| {})?.is_some());
        }
        self.set_state(id, cancel, state)
    }

    fn can_run_now(&self) -> bool {
        self.held_by().is_none()
    }

    /// What of the network keeps uploads from running now.
    fn held_by(&self) -> Option<WaitingFor> {
        let net = self.connectivity.current();
        let wifi_only = self.cfg.lock().map(|c| c.wifi_only).unwrap_or(false);
        if !net.online {
            Some(WaitingFor::Internet)
        } else {
            (wifi_only && net.metered).then_some(WaitingFor::Wifi)
        }
    }

    fn cfg(&self) -> UploadConfig {
        self.cfg.lock().map(|c| c.clone()).unwrap_or_default()
    }

    fn link(&self) -> Result<Link> {
        Ok(lock(&self.link)?.clone())
    }

    /// New requests open new connections.
    fn renew_link(&self) {
        let Ok(mut link) = self.link.lock() else { return };
        match Link::new(&link.api, &self.cfg()) {
            Ok(new) => *link = new,
            Err(e) => tracing::warn!(error = %e, "no new HTTP client; keeping the old one"),
        }
    }

    fn slow(&self) -> Option<bool> {
        self.line.lock().ok().and_then(|l| l.slow())
    }

    /// The network is back or the person acted: waits for them are over.
    fn end_waits(&self) {
        let Ok(mut uploads) = self.queue.uploads.lock() else {
            return;
        };
        for m in uploads.values_mut() {
            let waits = matches!(m.state, UploadState::Queued | UploadState::Waiting);
            if waits && m.not_before_ms > 0 && m.waiting_for != Some(WaitingFor::Server) {
                m.attempts = 0;
                m.not_before_ms = 0;
                if let Err(e) = self.queue.store.save(m) {
                    tracing::warn!(error = %e, "wait not saved");
                }
            }
        }
    }

    /// The server has `offset` bytes, also when that is less than it said before: it knows. Anything new sets the
    /// waits back.
    /// `piece`: it was heard as the answer to a piece, not by asking.
    fn accept(&self, id: &str, offset: u64, piece: bool) -> Result<()> {
        let result = self.update(id, |m| {
            if offset < m.offset {
                m.refusals = 0; // explained: what was refused lay behind a gap
            }
            if offset > m.offset {
                m.attempts = 0;
                m.refusals = 0;
                m.clear_error();
            }
            m.offset = offset;
        });
        let m = match result {
            // A full disk does not stop an upload: the server knows the offset
            Err(Error::Storage(e)) => {
                tracing::warn!(error = %e, "offset not saved");
                self.snapshot(id)?
            }
            other => other?,
        };
        let settle = self.cfg().piece_time.mul_f64(0.4);
        if let Ok(mut left) = self.left.lock() {
            let now = tokio::time::Instant::now();
            let left = left.entry(id.to_owned()).or_default();
            if piece {
                left.saved(now, m.offset, m.file_size, settle);
            } else {
                left.resumed(now, m.offset);
            }
        }
        self.emit_progress(id, m.offset, m.file_size);
        Ok(())
    }

    /// Uploads that are sending, first in the queue first.
    fn sending(&self) -> Vec<String> {
        let Ok(uploads) = self.queue.uploads.lock() else {
            return vec![];
        };
        let mut v: Vec<_> = uploads
            .values()
            .filter(|m| m.state == UploadState::Uploading)
            .map(|m| (-i64::from(m.request.priority), m.created_at_ms, m.id.clone()))
            .collect();
        v.sort();
        v.into_iter().map(|(_, _, id)| id).collect()
    }

    async fn schedule_loop(self: Arc<Self>) {
        loop {
            if self.shutdown.is_cancelled() {
                return;
            }
            let next = self.clone().spawn_runnable().unwrap_or_else(|e| {
                tracing::warn!(error = %e, "upload scheduling failed");
                SCHEDULE_CHECK
            });
            self.clone().renew_finish_by();
            tokio::select! {
                _ = self.shutdown.cancelled() => return,
                _ = self.wake.notified() => {}
                _ = tokio::time::sleep(next) => {}
            }
        }
    }

    /// Asks for the last day of the unfinished uploads whose answer is old. Every byte moves the day, and it also
    /// comes and goes while an upload rests. Nothing waits for the answer.
    fn renew_finish_by(self: Arc<Self>) {
        let due: Vec<_> = {
            let (Ok(uploads), Ok(ask)) = (self.queue.uploads.lock(), self.ask_finish_by.lock()) else {
                return;
            };
            let now = tokio::time::Instant::now();
            uploads
                .values()
                .filter(|m| !matches!(m.state, UploadState::Done | UploadState::Cancelled))
                .filter(|m| m.target.is_some() && ask.get(&m.id).is_none_or(|at| *at <= now))
                .filter_map(|m| Some((m.id.clone(), m.video_id.clone()?, m.request.channel_id.clone())))
                .collect()
        };
        if due.is_empty() || !self.can_run_now() || self.asking_finish_by.swap(true, Ordering::SeqCst) {
            return;
        }
        tokio::spawn(async move {
            for (id, video_id, channel_id) in due {
                tokio::select! {
                    () = self.shutdown.cancelled() => break,
                    () = self.ask_finish_by(&id, video_id, channel_id) => {}
                }
            }
            self.asking_finish_by.store(false, Ordering::SeqCst);
        });
    }

    async fn ask_finish_by(&self, id: &str, video_id: String, header_channel_id: Option<String>) {
        let Ok(link) = self.link() else { return };
        let params = aun_api::GetVideoUploadStatusParams {
            id: video_id,
            header_channel_id,
        };
        let day = match link.api.get_video_upload_status(&params).await {
            Ok(answer) => answer.result.finish_by,
            Err(e) => {
                tracing::debug!(error = %e, "last day not renewed");
                self.asked_finish_by(id, self.cfg().finish_by_check / 12);
                return;
            }
        };
        self.asked_finish_by(id, self.cfg().finish_by_check);
        if self.snapshot(id).is_ok_and(|m| m.finish_by == day) {
            return;
        }
        let saved = {
            // Under `running`: not after the store was released or handed on
            let Ok(_running) = self.queue.running.lock() else {
                return;
            };
            if self.shutdown.is_cancelled() {
                return;
            }
            self.update(id, |m| m.finish_by = day)
        };
        match saved {
            // A failure was told with its error; it is not told again
            Ok(m) if !m.state.is_terminal() => self.emit_state(id, m.state, None),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "last day not saved"),
        }
    }

    fn asked_finish_by(&self, id: &str, again: Duration) {
        if let Ok(mut ask) = self.ask_finish_by.lock() {
            ask.insert(id.to_owned(), tokio::time::Instant::now() + again);
        }
    }

    /// Starts what may run; returns when to look again at the latest.
    fn spawn_runnable(self: Arc<Self>) -> Result<Duration> {
        let cfg = self.cfg();
        // One until the line is known to be good: a slow one is not shared
        let one = self.slow() != Some(false);
        let max = if one { 1 } else { cfg.max_parallel };
        let now = self.clock.now_ms();
        let held = self.held_by();
        if !self.could_run.swap(held.is_none(), Ordering::SeqCst) && held.is_none() {
            self.end_waits(); // the network is back
        }
        let mut told = vec![];
        let mut running = lock(&self.queue.running)?;
        // Checked under `running`, which `shutdown()` and the next engine's opening also take: nothing
        // starts after the store was released or handed on.
        if self.shutdown.is_cancelled() {
            return Ok(SCHEDULE_CHECK);
        }
        let mut next = SCHEDULE_CHECK;
        let candidates: Vec<String> = {
            let mut uploads = lock(&self.queue.uploads)?;
            let mut list: Vec<&mut UploadManifest> = uploads.values_mut().collect();
            list.sort_by(|a, b| {
                b.request
                    .priority
                    .cmp(&a.request.priority)
                    .then(a.created_at_ms.cmp(&b.created_at_ms))
            });
            let mut out = vec![];
            let mut line_down = false;
            for m in list {
                if !matches!(m.state, UploadState::Queued | UploadState::Waiting)
                    || running.contains_key(&m.id)
                {
                    continue;
                }
                if let Some(why) = held {
                    if m.state != UploadState::Waiting || m.waiting_for != Some(why) {
                        m.state = UploadState::Waiting;
                        m.waiting_for = Some(why);
                        self.queue.store.save(m)?;
                        told.push(m.id.clone());
                    }
                    continue;
                }
                // A wait of ours is never longer than `max_wait`: more means the clock was set back
                let ours = m.waiting_for != Some(WaitingFor::Server);
                let skewed = ours && m.not_before_ms > now.saturating_add(cfg.max_wait.as_millis() as i64);
                if m.not_before_ms <= now || skewed {
                    if !line_down {
                        out.push(m.id.clone());
                    }
                    continue;
                }
                next = next.min(Duration::from_millis((m.not_before_ms - now) as u64));
                if one
                    && m.waiting_for == Some(WaitingFor::Internet)
                    && matches!(m.last_error_kind.as_deref(), Some("network" | "offline"))
                {
                    // Its line is the others' line too, and it goes first
                    line_down = true;
                }
            }
            out
        };
        for id in &told {
            self.emit_state(id, UploadState::Waiting, None);
        }
        for id in candidates {
            if running.len() >= max {
                break;
            }
            let token = self.shutdown.child_token();
            running.insert(id.clone(), token.clone());
            self.runs.send_modify(|runs| *runs += 1);
            let inner = self.clone();
            tokio::spawn(async move {
                inner.clone().run_one(&id, token).await;
                if let Ok(mut r) = inner.queue.running.lock() {
                    r.remove(&id);
                    inner.queue.release_if_idle(&r);
                }
                inner.runs.send_modify(|runs| *runs -= 1);
                if let Some(engine) = inner.queue.engine() {
                    engine.wake.notify_one();
                }
            });
        }
        Ok(next)
    }

    async fn run_one(self: Arc<Self>, id: &str, cancel: CancellationToken) {
        match self.process(id, &cancel).await {
            Ok(Outcome::Done | Outcome::DoneElsewhere | Outcome::Interrupted) => {}
            Ok(Outcome::Waiting) => {
                let why = self.held_by().unwrap_or(WaitingFor::Internet);
                let m = self.advance(id, &cancel, |m| {
                    m.state = UploadState::Waiting;
                    m.waiting_for = Some(why);
                });
                if matches!(m, Ok(Some(_))) {
                    self.emit_state(id, UploadState::Waiting, None);
                }
            }
            Ok(Outcome::Turn) => {
                let _ = self.set_state(id, &cancel, UploadState::Queued);
            }
            Err(e) => self.handle_error(id, &cancel, e).await,
        }
        if self.snapshot(id).is_ok_and(|m| m.state.is_terminal())
            && let Ok(mut left) = self.left.lock()
        {
            left.remove(id);
        }
    }

    async fn verdict(&self, m: &UploadManifest, error: &Error) -> Verdict {
        match error {
            Error::RateLimited { retry_after } => Verdict::Wait(
                WaitingFor::Server,
                Some(retry_after.unwrap_or(Duration::from_secs(60))),
            ),
            // The server is still busy with the video: it ends by itself, however long it takes
            e if e.code() == Some("job_in_progress") => Verdict::Wait(WaitingFor::Server, None),
            e if Self::resume_refused(e) || Self::reupload_refused(m, e) => Verdict::Stop,
            e if passes(e) => Verdict::Wait(WaitingFor::Internet, None),
            Error::Unauthorized { .. } => {
                let Ok(link) = self.link() else {
                    return Verdict::Refused;
                };
                if link.api.bearer().await.is_some() {
                    return Verdict::Refused;
                }
                // No token: signed out, or only without a line to renew it
                match link.api.refresh_bearer().await {
                    Err(e) if passes(&e) => Verdict::Wait(WaitingFor::Internet, None),
                    Ok(Some(_)) => Verdict::Refused,
                    _ => Verdict::Wait(WaitingFor::SignIn, None),
                }
            }
            Error::Conflict { .. } => Verdict::Refused,
            _ => Verdict::Stop,
        }
    }

    async fn handle_error(&self, id: &str, cancel: &CancellationToken, e: Error) {
        let Ok(m) = self.snapshot(id) else { return };
        let verdict = self.verdict(&m, &e).await;
        let cfg = self.cfg();
        let now = self.clock.now_ms();
        let result = self.advance(id, cancel, |m| {
            m.last_error = Some(e.to_string());
            m.last_error_kind = Some(e.kind().into());
            m.last_error_code = e.code().map(str::to_owned);
            let (why, wait) = match verdict {
                Verdict::Wait(why, wait) => (why, wait),
                Verdict::Refused if m.refusals + 1 < cfg.max_attempts => {
                    m.refusals += 1;
                    (WaitingFor::Internet, None)
                }
                Verdict::Refused | Verdict::Stop => {
                    m.state = UploadState::Failed;
                    m.waiting_for = None;
                    return;
                }
            };
            let wait = wait.unwrap_or_else(|| {
                m.attempts = m.attempts.saturating_add(1);
                // Half as long again each time: a line that comes back unannounced is found soon
                let grown = cfg.retry_base.as_secs_f64() * 1.5_f64.powi(m.attempts.min(40) as i32);
                spread(Duration::from_secs_f64(grown.min(cfg.max_wait.as_secs_f64())))
            });
            m.state = UploadState::Waiting;
            m.waiting_for = Some(why);
            m.not_before_ms = now + wait.as_millis() as i64;
        });
        if let Ok(Some(m)) = result {
            self.emit_state(id, m.state, Some(&e));
        }
    }

    fn snapshot(&self, id: &str) -> Result<UploadManifest> {
        lock(&self.queue.uploads)?
            .get(id)
            .cloned()
            .ok_or_else(|| Error::not_found(format!("upload {id}")))
    }

    /// Stops if the user paused/cancelled or the engine is shutting down.
    fn interrupted(&self, id: &str, cancel: &CancellationToken) -> bool {
        cancel.is_cancelled()
            || self
                .snapshot(id)
                .map(|m| matches!(m.state, UploadState::Paused | UploadState::Cancelled))
                .unwrap_or(true)
    }

    fn reopen(&self, source_id: &str) -> Result<Arc<dyn UploadSource>> {
        let opener = lock(&self.source_opener)?
            .clone()
            .ok_or_else(|| Error::Platform("upload source opener missing; register one and retry".into()))?;
        opener.reopen(source_id.to_owned())
    }

    async fn process(self: &Arc<Self>, id: &str, cancel: &CancellationToken) -> Result<Outcome> {
        let m = self.snapshot(id)?;
        let engine = self.clone();
        let manifest = m.clone();
        let source = blocking(move || OpenSource::open(&engine, &manifest)).await?;
        if self.interrupted(id, cancel) {
            return Ok(Outcome::Interrupted);
        }
        if !self.can_run_now() {
            return Ok(Outcome::Waiting);
        }

        // 1. Checksum
        let compute = self.cfg.lock().map(|c| c.compute_checksum).unwrap_or(true);
        if compute && m.sha256.is_none() {
            if !self.enter(id, cancel, UploadState::Hashing)? {
                return Ok(Outcome::Interrupted);
            }
            let source = source.clone();
            let token = cancel.clone();
            let hash = blocking(move || source.checksum(&token)).await?;
            self.update(id, |m| m.sha256 = Some(hash))?;
        }
        if self.interrupted(id, cancel) {
            return Ok(Outcome::Interrupted);
        }

        // 2. Upload session (never re-initiated once stored)
        let m = self.snapshot(id)?;
        if m.target.is_none() && !self.enter(id, cancel, UploadState::Initiating)? {
            return Ok(Outcome::Interrupted);
        }
        if m.video_id.is_none() || m.ends_hash.is_none() {
            let fingerprint = {
                let source = source.clone();
                let name = m.request.picked_name();
                let token = cancel.clone();
                blocking(move || {
                    let fp = crate::fingerprint::fingerprint(
                        name,
                        m.file_size,
                        m.file_mtime_ms,
                        |offset, len| {
                            if token.is_cancelled() {
                                return Err(Error::Cancelled);
                            }
                            source.read(offset, len)
                        },
                    )?;
                    source.validate()?;
                    if let OpenSource::Path(path, _) = &source
                        && file_identity(path)? != (m.file_size, m.file_mtime_ms)
                    {
                        return Err(OpenSource::changed());
                    }
                    Ok(fp)
                })
                .await?
            };
            if self.interrupted(id, cancel) {
                return Ok(Outcome::Interrupted);
            }
            self.update(id, |m| m.ends_hash = Some(fingerprint.hash.clone()))?;
            if m.video_id.is_none() {
                self.initiate(id, fingerprint).await?;
            }
        }
        if self.snapshot(id)?.target.is_none() {
            // A re-upload into an existing video: its first session comes from upload/resume
            self.reauthorise(id).await?;
        }

        // 3. TUS transfer
        match self.transfer(id, &source, cancel).await? {
            Outcome::Done => {}
            // Not completed again: that would save the size of our file over that of the one it has
            Outcome::DoneElsewhere => return self.finish(id),
            other => return Ok(other),
        }

        source.validate_stream().await?;
        if self.interrupted(id, cancel) {
            return Ok(Outcome::Interrupted);
        }

        // 4. Complete
        if !self.set_state(id, cancel, UploadState::Completing)? {
            return Ok(Outcome::Interrupted);
        }
        let m = self.snapshot(id)?;
        let video_id = m.video_id.clone().unwrap_or_default();
        self.link()?
            .api
            .post_upload_complete_endpoint(
                &aun_api::PostUploadCompleteEndpointParams {
                    header_channel_id: m.request.channel_id.clone(),
                },
                &aun_api::PostUploadCompleteEndpointBody {
                    video_id,
                    file_size: Some(m.file_size as f64),
                    duration: None,
                },
            )
            .await?;
        self.finish(id)
    }

    /// The server has the video, so a pause (or shutdown) during the last request changes nothing.
    /// A cancel stays: the user was told the upload is cancelled.
    fn finish(&self, id: &str) -> Result<Outcome> {
        let m = self.update(id, |m| {
            if !m.state.is_terminal() {
                m.state = UploadState::Done;
                m.offset = m.file_size;
                m.waiting_for = None;
                m.finish_by = None;
                m.clear_error();
            }
        })?;
        if m.state != UploadState::Done {
            return Ok(Outcome::Interrupted);
        }
        self.save_uptime();
        self.emit_state(id, UploadState::Done, None);
        Ok(Outcome::Done)
    }

    fn save_uptime(&self) {
        if self.shutdown.is_cancelled() {
            return; // the next engine may know more
        }
        let saved = self.link().and_then(|link| {
            let up = lock(&self.line)?.uptime().clone();
            self.queue
                .store
                .save_uptime(&self.account_id, &link.api.config().base_url, &up)
        });
        if let Err(e) = saved {
            tracing::warn!(error = %e, "what is known about the line was not saved");
        }
    }

    async fn initiate(
        &self,
        id: &str,
        fingerprint: aun_api::PostUploadInitiateEndpointBodyFingerprint,
    ) -> Result<()> {
        let m = self.snapshot(id)?;
        let r = &m.request;
        let opt_map = |b: &BTreeMap<String, String>| (!b.is_empty()).then(|| b.clone());
        let body = aun_api::PostUploadInitiateEndpointBody {
            title: r.title.clone(),
            description: r.description.clone(),
            file_size: m.file_size as f64,
            mime_type: r.mime_type.clone(),
            is_public: r.is_public.filter(|_| r.visibility.is_none()),
            visibility: r.visibility.map(|value| value.as_str().into()),
            is_draft: r.is_draft.then_some(true),
            tags: r.tags.clone(),
            title_localized: opt_map(&r.title_localized),
            description_localized: opt_map(&r.description_localized),
            category: r.category.clone(),
            fingerprint: Some(fingerprint),
            ..Default::default()
        };
        let resp = self
            .link()?
            .api
            .post_upload_initiate_endpoint(
                &aun_api::PostUploadInitiateEndpointParams {
                    header_channel_id: r.channel_id.clone(),
                },
                &body,
            )
            .await?;
        let res = resp.result;
        if res.video_id.is_empty() || res.tus_session_id.is_empty() {
            return Err(Error::Http {
                status: 200,
                code: None,
                message: "initiate returned no videoId/tusSessionId".into(),
            });
        }
        let endpoint = self.tus_endpoint();
        let chunk = self.chunk_size(res.chunk_size as u64);
        let least = res.min_chunk_size.unwrap_or(0.0) as u64;
        self.update(id, |m| {
            m.video_id = Some(res.video_id);
            m.tus_session_id = Some(res.tus_session_id);
            m.target = Some(TusTarget::Proxy { endpoint });
            m.chunk_size = chunk;
            m.min_chunk_size = least;
            m.upload_url = None;
            m.create_sent = false;
            m.offset = 0;
            m.finish_by = res.finish_by;
            // The server answered: whatever it waited for is there
            m.attempts = 0;
            m.refusals = 0;
        })?;
        self.asked_finish_by(id, self.cfg().finish_by_check);
        Ok(())
    }

    /// `upload/resume` refusing: 409 without a code is a video that already finished uploading
    /// (`completed`); 409 `import_reupload` is a video only its import sends again.
    fn resume_error(error: Error) -> Error {
        match error {
            Error::Conflict { code: None, message } => Error::Conflict {
                code: Some("completed".into()),
                message,
            },
            other => other,
        }
    }

    fn is_completed(error: &Error) -> bool {
        matches!(error, Error::Conflict { code: Some(code), .. } if code == "completed")
    }

    /// Whether `error` is `upload/resume` saying the video finished or is the import's to send
    /// again: final for any upload, retrying would not change the answer.
    fn resume_refused(error: &Error) -> bool {
        matches!(error, Error::Conflict { code: Some(code), .. } if code == "completed" || code == "import_reupload")
    }

    /// Whether `error` ends a re-upload that has not opened its first session: the video finished,
    /// is the import's to send again, or is gone. Retrying would not change the answer.
    fn reupload_refused(m: &UploadManifest, error: &Error) -> bool {
        m.request.reupload_video_id.is_some()
            && m.target.is_none()
            && matches!(error, Error::Conflict { .. } | Error::NotFound { .. })
    }

    fn tus_endpoint(&self) -> String {
        self.cfg
            .lock()
            .ok()
            .and_then(|c| c.tus_endpoint.clone())
            .unwrap_or_else(|| {
                let base = self
                    .link()
                    .map(|l| l.api.config().base_url.clone())
                    .unwrap_or_default();
                format!("{base}/api/videos/tus")
            })
    }

    fn chunk_size(&self, server: u64) -> u64 {
        let over = self.cfg.lock().ok().and_then(|c| c.chunk_size);
        over.unwrap_or(if server > 0 { server } else { 5 * 1024 * 1024 })
            .clamp(MIN_PIECE, MAX_PIECE)
    }

    /// The proxy answered 404/410 (its session or upload is gone): ask `upload/resume` for a new
    /// proxy session. When the server still holds an upload of this same file ([`Self::is_same_file`]),
    /// continue it at `{tus}/{tusUploadId}` from the server's offset; otherwise create a new upload with
    /// the new session. Every request goes through the proxy with the bearer token.
    async fn reauthorise(&self, id: &str) -> Result<()> {
        let m = self.snapshot(id)?;
        let video_id = m
            .video_id
            .clone()
            .ok_or_else(|| Error::Internal("no video id".into()))?;
        let r = self
            .link()?
            .api
            .get_upload_resume_endpoint(&aun_api::GetUploadResumeEndpointParams {
                video_id,
                header_channel_id: m.request.channel_id.clone(),
            })
            .await
            .map_err(Self::resume_error)?
            .result;
        if r.tus_session_id.is_empty() {
            return Err(Error::Http {
                status: 200,
                code: None,
                message: "upload/resume returned no tusSessionId".into(),
            });
        }
        let endpoint = self.tus_endpoint();
        let size = r.tus_upload_file_size.map(|size| size as u64);
        let mut upload_url = None;
        if let Some(named) = r.tus_upload_id.filter(|u| !u.is_empty())
            && size.is_none_or(|size| size == m.file_size)
        {
            let named = aun_api::client::encode_path(&named)?;
            let url = format!("{}/{named}", endpoint.trim_end_matches('/'));
            // Its own, when the answer to the request that created it was lost. Not a byte was sent to that one
            // yet, and to one without bytes any file can be sent.
            let file = (size, r.tus_upload_file_name, r.tus_upload_file_hash);
            if self.is_same_file(&m, &named, file)?
                || (m.create_sent && self.is_empty(&endpoint, &url).await?)
            {
                upload_url = Some(url);
            }
        }
        let chunk = self.chunk_size(r.chunk_size as u64);
        let least = r.min_chunk_size.unwrap_or(0.0) as u64;
        self.update(id, |m| {
            m.target = Some(TusTarget::Proxy { endpoint });
            m.tus_session_id = Some(r.tus_session_id);
            m.create_sent = false;
            if upload_url.is_none() {
                m.offset = 0;
            } // else HEAD says; until then the number shown stays
            m.upload_url = upload_url;
            m.chunk_size = chunk;
            m.min_chunk_size = least;
            m.finish_by = r.finish_by;
        })?;
        self.asked_finish_by(id, self.cfg().finish_by_check);
        Ok(())
    }

    async fn is_empty(&self, endpoint: &str, upload_url: &str) -> Result<bool> {
        let target = TusTarget::Proxy {
            endpoint: endpoint.to_owned(),
        };
        let link = self.link()?;
        let bearer = link.api.bearer().await;
        match link.tus.offset(&target, bearer.as_deref(), upload_url).await {
            Ok(offset) => Ok(offset == 0),
            Err(Error::NotFound { .. } | Error::Http { status: 410, .. }) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Whether the upload `named` by the server holds bytes of the file of `m`. The server says what it knows of
    /// its file (size, name, hash of the ends) and compares nothing: a video can be given another file.
    fn is_same_file(
        &self,
        m: &UploadManifest,
        named: &str,
        (size, name, hash): (Option<u64>, Option<String>, Option<String>),
    ) -> Result<bool> {
        let is_at = |m: &UploadManifest| {
            let url = m.upload_url.as_deref().unwrap_or_default();
            url.rsplit('/').next() == Some(named)
        };
        if is_at(m) {
            return Ok(true);
        }
        // An earlier one: known by the content, from the server or when this device sent it, else by size and name
        let hashes = hash.filter(|h| !h.is_empty()).zip(m.ends_hash.clone());
        let same_ends = hashes.map(|(theirs, ours)| theirs == ours);
        if same_ends == Some(false) {
            return Ok(false);
        }
        let uploads = lock(&self.queue.uploads)?;
        let earlier: Vec<_> = uploads
            .values()
            .filter(|e| e.id != m.id && e.video_id == m.video_id && e.sha256.is_some())
            .collect();
        let same = |e: &&UploadManifest| e.file_size == m.file_size && e.sha256 == m.sha256;
        if earlier.iter().any(|e| is_at(e)) {
            return Ok(earlier.iter().filter(|e| is_at(e)).all(same));
        }
        if same_ends == Some(true) {
            return Ok(true);
        }
        let kept = name
            .filter(|name| !name.is_empty())
            .or_else(|| m.request.reupload_file_name.clone())
            .filter(|name| !name.is_empty());
        let same_name = kept
            .zip(m.request.picked_name())
            .is_some_and(|(kept, picked)| kept.nfc().eq(picked.nfc()));
        Ok(size.is_some() && same_name && earlier.iter().all(same))
    }

    fn metadata(m: &UploadManifest) -> BTreeMap<String, String> {
        let mut meta = BTreeMap::new();
        // The same name as in the fingerprint
        let filename = m.request.picked_name().unwrap_or_else(|| "video".into());
        meta.insert("filename".into(), filename);
        if let Some(hash) = &m.ends_hash {
            meta.insert("filehash".into(), hash.clone());
        }
        meta.insert("filetype".into(), m.request.mime_type.clone());
        meta.insert("title".into(), m.request.title.clone());
        if let Some(s) = &m.tus_session_id {
            meta.insert("tusSessionId".into(), s.clone());
        }
        if let Some(v) = &m.video_id {
            meta.insert("videoId".into(), v.clone());
        }
        meta
    }

    async fn transfer(&self, id: &str, source: &OpenSource, cancel: &CancellationToken) -> Result<Outcome> {
        let mut lost_empty = 0;
        let mut reauthorised = false;
        let mut refreshed = false;
        let m = self.snapshot(id)?;
        // After a long wait one try is enough; the quick ones are for an upload that was moving
        let mut breaks = if m.attempts > 0 { QUICK_WAITS.len() } else { 0 };
        let mut furthest = m.offset;
        let mut asked_finished = false;
        loop {
            let mut moved = false;
            let was_last = self.snapshot(id)?.last_piece_sent;
            let result = self.transfer_once(id, source, cancel, &mut moved).await;
            let m = self.snapshot(id)?;
            // New bytes are there: whatever went wrong before is over
            if moved {
                (refreshed, breaks, asked_finished) = (false, 0, false);
            }
            // Whose bytes finished the video: ours when the answer to our last piece got lost
            let finished = || {
                if was_last || m.last_piece_sent {
                    Outcome::Done
                } else {
                    Outcome::DoneElsewhere
                }
            };
            if m.offset > furthest {
                furthest = m.offset;
                reauthorised = false;
            }
            match result {
                Err(TransferError::Tus(error)) if Self::is_completed(&error) => return Ok(finished()),
                // 404/410: the proxy session (or direct authorisation) or the upload is gone. Once
                // after the server accepted bytes; a few times, with growing waits, before
                // that: the video host can answer 201 to a create and then not know the upload.
                Err(TransferError::Tus(
                    error @ (Error::NotFound { .. } | Error::Http { status: 410, .. }),
                )) => {
                    let wait = if m.bytes_accepted {
                        if std::mem::replace(&mut reauthorised, true) {
                            return Err(error);
                        }
                        0
                    } else {
                        let Some(wait) = LOST_UPLOAD_WAITS.get(lost_empty) else {
                            return Err(error);
                        };
                        lost_empty += 1;
                        *wait
                    };
                    let gone = m.upload_url.clone();
                    // Before the wait: a deleted, finished or foreign video is known here at once
                    match self.reauthorise(id).await {
                        Err(e) if Self::is_completed(&e) => return Ok(finished()),
                        other => other?,
                    }
                    // The server still names the upload that just answered 404/410: it is asked once more. Only
                    // when that says the same (its bytes were lost, e.g. a video flagged needs_reupload) a new
                    // one starts with the new session.
                    if let Some(url) = gone.filter(|url| {
                        self.snapshot(id)
                            .is_ok_and(|m| m.upload_url.as_ref() == Some(url))
                    }) && self.is_gone(id, &url).await?
                    {
                        self.update(id, |m| m.upload_url = None)?;
                    }
                    if let Some(stopped) = self.wait_to_recover(id, wait, cancel).await {
                        return Ok(stopped);
                    }
                }
                Err(TransferError::Tus(error @ (Error::Unauthorized { .. } | Error::Forbidden { .. })))
                    if !refreshed =>
                {
                    refreshed = true;
                    let direct = matches!(m.target, Some(TusTarget::Direct { .. }));
                    if direct {
                        self.reauthorise(id).await?; // signature expired
                    } else if self.link()?.api.refresh_bearer().await?.is_none() {
                        return Err(error);
                    }
                }
                // The line broke or stood still, or the server is busy: ask where it is and go on
                Err(TransferError::Tus(error))
                    if (passes(&error) && !matches!(error, Error::RateLimited { .. }))
                        || matches!(error, Error::Conflict { .. }) =>
                {
                    tracing::debug!(error = %error, offset = m.offset, "piece not accepted");
                    if matches!(error, Error::Network(_)) {
                        self.renew_link();
                    }
                    // A 409 that names no other place: asking for the offset may answer the same for ever
                    if matches!(error, Error::Conflict { .. })
                        && error.code() != Some(crate::tus::OFFSET_MISMATCH)
                        && !std::mem::replace(&mut asked_finished, true)
                        && self.is_finished(&m).await?
                    {
                        return Ok(finished());
                    }
                    let Some(wait) = QUICK_WAITS.get(breaks) else {
                        return Err(error);
                    };
                    breaks += 1;
                    if let Some(stopped) = self.wait_to_recover(id, *wait, cancel).await {
                        return Ok(stopped);
                    }
                }
                Ok(outcome) => return Ok(outcome),
                Err(TransferError::Tus(error) | TransferError::Local(error)) => return Err(error),
            }
        }
    }

    /// Whether the server has the whole video, from whichever upload. Asks for a new session and does not use it:
    /// this upload keeps its place when the answer is no.
    async fn is_finished(&self, m: &UploadManifest) -> Result<bool> {
        let params = aun_api::GetUploadResumeEndpointParams {
            video_id: m.video_id.clone().unwrap_or_default(),
            header_channel_id: m.request.channel_id.clone(),
        };
        let answer = self.link()?.api.get_upload_resume_endpoint(&params).await;
        match answer.map_err(Self::resume_error) {
            Ok(_) => Ok(false),
            Err(e) if Self::is_completed(&e) => Ok(true),
            Err(e) => Err(e),
        }
    }

    async fn is_gone(&self, id: &str, upload_url: &str) -> Result<bool> {
        let Some(target) = self.snapshot(id)?.target else {
            return Ok(true);
        };
        let link = self.link()?;
        let bearer = link.api.bearer().await;
        let answer = link.tus.offset(&target, bearer.as_deref(), upload_url).await;
        Ok(matches!(
            answer,
            Err(Error::NotFound { .. } | Error::Http { status: 410, .. })
        ))
    }

    /// Waits `halves` of `retry_base`. Returns early with the outcome when the upload is paused,
    /// cancelled or shut down, or when the network no longer allows uploading.
    async fn wait_to_recover(&self, id: &str, halves: u32, cancel: &CancellationToken) -> Option<Outcome> {
        let base = self
            .cfg
            .lock()
            .map(|c| c.retry_base)
            .unwrap_or(Duration::from_secs(2));
        let until = tokio::time::Instant::now() + base.saturating_mul(halves) / 2;
        loop {
            if self.interrupted(id, cancel) {
                return Some(Outcome::Interrupted);
            }
            if !self.can_run_now() {
                return Some(Outcome::Waiting);
            }
            let left = until.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return None;
            }
            tokio::select! {
                () = tokio::time::sleep(left.min(NETWORK_CHECK)) => {}
                () = cancel.cancelled() => {}
            }
        }
    }

    async fn transfer_once(
        &self,
        id: &str,
        source: &OpenSource,
        cancel: &CancellationToken,
        moved: &mut bool,
    ) -> std::result::Result<Outcome, TransferError> {
        let m = self.snapshot(id)?;
        if m.upload_url.is_none() && m.create_sent {
            // Whether the server made the upload was never heard: it is asked, not told again
            self.reauthorise(id).await.map_err(TransferError::Tus)?;
        }
        let m = self.snapshot(id)?;
        let target = m
            .target
            .clone()
            .ok_or_else(|| Error::Internal("no TUS target".into()))?;
        let link = self.link()?;
        let bearer = link.api.bearer().await;
        let size = m.file_size;

        let upload_url = match &m.upload_url {
            Some(u) => {
                // Resync with the server: it is the source of truth for the offset.
                let offset = link
                    .tus
                    .offset(&target, bearer.as_deref(), u)
                    .await
                    .map_err(TransferError::Tus)?;
                *moved |= offset > m.offset;
                self.accept(id, offset.min(size), false)?;
                u.clone()
            }
            None => {
                // Stopped meanwhile: no upload is created for it
                if self.advance(id, cancel, |m| m.create_sent = true)?.is_none() {
                    return Ok(Outcome::Interrupted);
                }
                let created = link
                    .tus
                    .create(&target, bearer.as_deref(), size, &Self::metadata(&m))
                    .await;
                let url = match created {
                    Err(e) => {
                        if !passes(&e) {
                            self.update(id, |m| m.create_sent = false)?; // refused: there is none
                        }
                        return Err(TransferError::Tus(e));
                    }
                    Ok(url) => url,
                };
                self.update(id, |m| {
                    m.upload_url = Some(url.clone());
                    m.create_sent = false;
                    m.offset = 0;
                })?;
                self.accept(id, 0, false)?;
                url
            }
        };
        let m = self.snapshot(id)?;
        if (m.state != UploadState::Uploading || m.waiting_for.is_some())
            && !self.set_state(id, cancel, UploadState::Uploading)?
        {
            return Ok(Outcome::Interrupted);
        }

        let mut offset = m.offset;
        while offset < size {
            if self.interrupted(id, cancel) {
                return Ok(Outcome::Interrupted);
            }
            if !self.can_run_now() {
                return Ok(Outcome::Waiting);
            }
            let sending = self.sending();
            if self.slow() == Some(true) && sending.first().is_some_and(|first| first != id) {
                return Ok(Outcome::Turn);
            }
            source.validate_stream().await?;
            let now = self.snapshot(id)?;
            let (most, least) = (now.chunk_size.max(MIN_PIECE), now.min_chunk_size);
            let len = {
                let mut line = lock(&self.line)?;
                line.at_least(least);
                line.piece(most).min(size - offset)
            };
            let m = if offset + len == size && !m.last_piece_sent {
                self.update(id, |m| m.last_piece_sent = true)?
            } else {
                m.clone()
            };
            let began = tokio::time::Instant::now();
            let sent = self
                .send_piece(&m, &target, &upload_url, source, offset..offset + len, cancel)
                .await?;
            let now = match sent {
                Piece::Accepted(now) => now.min(size),
                Piece::Stopped(outcome) => return Ok(outcome),
            };
            let (told, known) = {
                let mut line = lock(&self.line)?;
                let before = (line.tells_slow(), line.slow());
                if offset + len == size && line.good() {
                    line.file_answered(); // mostly the server's time: it tells nothing about the line
                } else {
                    line.accepted(len, began.elapsed(), sending.len(), self.throttle.rate());
                }
                (line.tells_slow() != before.0, line.slow() != before.1)
            };
            if told {
                for id in self.sending() {
                    self.emit_state(&id, UploadState::Uploading, None);
                }
            }
            if known {
                self.wake.notify_one(); // others may start now
            }
            if now <= offset {
                self.accept(id, now, false)?;
                return Err(TransferError::Tus(Error::conflict(
                    "TUS upload did not move on".into(),
                )));
            }
            offset = now;
            *moved = true;
            self.accept(id, offset, true)?;
            source.validate_stream().await?;
        }
        Ok(Outcome::Done)
    }

    /// Sends one piece. Ends early when the upload is stopped, the network goes or changes, or the
    /// connection stands still.
    async fn send_piece(
        &self,
        m: &UploadManifest,
        target: &TusTarget,
        upload_url: &str,
        source: &OpenSource,
        range: std::ops::Range<u64>,
        cancel: &CancellationToken,
    ) -> std::result::Result<Piece, TransferError> {
        let link = self.link()?;
        let cfg = self.cfg();
        let network = lock(&self.network)?.clone();
        let len = range.end - range.start;
        let offset = range.start;
        let read_error = Arc::new(Mutex::new(None));
        let moved = Arc::new(Moved {
            at: Mutex::new(tokio::time::Instant::now()),
            ours: AtomicBool::new(false),
            handed: AtomicBool::new(false),
        });
        let body = self.chunk_body(
            source.clone(),
            range,
            cancel.clone(),
            read_error.clone(),
            moved.clone(),
        );
        // Twice as long after each wait: a line can be slower than anything we expect
        let (silence, good) = {
            let line = lock(&self.line)?;
            (line.silence(len).max(cfg.stall_after), line.good())
        };
        let patience = (silence * (1 << m.attempts.min(3))).max(NETWORK_CHECK);
        let last_answer = (good && offset + len == m.file_size).then(|| patience.max(cfg.last_answer_after));
        let bearer = link.api.bearer().await;
        let began = tokio::time::Instant::now();
        let mut request = std::pin::pin!(link.tus.patch(
            target,
            bearer.as_deref(),
            upload_url,
            offset,
            body,
            len,
            PIECE_TIMEOUT
        ));
        let mut offline_since: Option<tokio::time::Instant> = None;
        let mut asked = tokio::time::Instant::now();
        let result = loop {
            tokio::select! {
                result = &mut request => break result,
                () = cancel.cancelled() => return Ok(Piece::Stopped(Outcome::Interrupted)),
                () = network.cancelled() => break Err(Error::Network("the network changed".into())),
                () = tokio::time::sleep(NETWORK_CHECK) => {}
            }
            let patience = last_answer
                .filter(|_| moved.handed.load(Ordering::SeqCst))
                .unwrap_or(patience);
            if moved.still_for() >= patience {
                break Err(Error::Network(format!(
                    "nothing moved for {} s",
                    patience.as_secs()
                )));
            }
            if asked.elapsed() < SCHEDULE_CHECK {
                continue; // asking the system costs battery
            }
            asked = tokio::time::Instant::now();
            match self.held_by() {
                Some(WaitingFor::Wifi) => return Ok(Piece::Stopped(Outcome::Waiting)),
                // The system may say so for a moment while it changes networks
                Some(_) => {
                    let since = *offline_since.get_or_insert_with(tokio::time::Instant::now);
                    if since.elapsed() >= cfg.stall_after / 10 {
                        return Ok(Piece::Stopped(Outcome::Waiting));
                    }
                }
                None => offline_since = None,
            }
        };
        if let Some(error) = lock(&read_error)?.take() {
            return Err(TransferError::Local(error));
        }
        match result {
            Ok(now) => Ok(Piece::Accepted(now)),
            Err(e) if cancel.is_cancelled() => {
                tracing::debug!(error = %e, "PATCH interrupted");
                Ok(Piece::Stopped(Outcome::Interrupted))
            }
            Err(e) => {
                if matches!(e, Error::Network(_)) {
                    // Until something last moved: a dead line that nobody told us about is not up
                    let up = began.elapsed().saturating_sub(moved.still_for());
                    lock(&self.line)?.broke(up, self.sending().len());
                    self.save_uptime();
                }
                if m.last_piece_sent && !passes(&e) {
                    self.update(&m.id, |m| m.last_piece_sent = false)?; // answered: not taken
                }
                Err(TransferError::Tus(e))
            }
        }
    }

    /// Streams bounded parts of a piece through the bandwidth cap.
    fn chunk_body(
        &self,
        source: OpenSource,
        range: std::ops::Range<u64>,
        cancel: CancellationToken,
        read_error: Arc<Mutex<Option<Error>>>,
        moved: Arc<Moved>,
    ) -> reqwest::Body {
        let throttle = self.throttle.clone();
        let stream = futures_util::stream::try_unfold(range, move |mut range| {
            let (source, cancel, throttle, read_error, moved) = (
                source.clone(),
                cancel.clone(),
                throttle.clone(),
                read_error.clone(),
                moved.clone(),
            );
            async move {
                if range.is_empty() {
                    moved.now(false);
                    return Ok(None);
                }
                if cancel.is_cancelled() {
                    return Err(std::io::Error::other("cancelled"));
                }
                moved.now(true);
                let offset = range.start;
                let len = (range.end - offset).min(PIECE);
                let read = blocking(move || source.read(offset, len)).await;
                let buf = read.map_err(|error| {
                    let io_error = std::io::Error::other(error.to_string());
                    if let Ok(mut slot) = read_error.lock() {
                        *slot = Some(error);
                    }
                    io_error
                })?;
                tokio::select! {
                    () = throttle.acquire(buf.len() as u64) => {}
                    () = cancel.cancelled() => return Err(std::io::Error::other("cancelled")),
                }
                moved.now(false);
                range.start += buf.len() as u64;
                moved.handed.store(range.is_empty(), Ordering::SeqCst);
                Ok(Some((bytes::Bytes::from(buf), range)))
            }
        });
        reqwest::Body::wrap_stream(stream)
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::Internal(e.to_string()))?
}

#[derive(Clone)]
enum OpenSource {
    Path(std::path::PathBuf, Arc<Mutex<std::fs::File>>),
    Stream {
        source: Arc<dyn UploadSource>,
        size: u64,
        fingerprint: String,
    },
}

impl OpenSource {
    fn open(engine: &Inner, m: &UploadManifest) -> Result<Self> {
        let source = match &m.source {
            UploadSourceKind::Path => {
                let path = std::path::PathBuf::from(&m.request.file_path);
                if file_identity(&path)? != (m.file_size, m.file_mtime_ms) {
                    return Err(Self::changed());
                }
                Self::Path(path.clone(), Arc::new(Mutex::new(std::fs::File::open(path)?)))
            }
            UploadSourceKind::Stream {
                source_id,
                fingerprint,
            } => Self::Stream {
                source: engine.reopen(source_id)?,
                size: m.file_size,
                fingerprint: fingerprint.clone(),
            },
        };
        source.validate()?;
        Ok(source)
    }

    fn changed() -> Error {
        Error::InvalidInput {
            code: Some(SOURCE_CHANGED.into()),
            message: "the upload source changed since it was queued; add it again".into(),
        }
    }

    async fn validate_stream(&self) -> Result<()> {
        if matches!(self, Self::Stream { .. }) {
            let source = self.clone();
            blocking(move || source.validate()).await?;
        }
        Ok(())
    }

    fn validate(&self) -> Result<()> {
        if let Self::Stream {
            source,
            size,
            fingerprint,
        } = self
            && (source.size()? != *size || source.fingerprint()? != *fingerprint)
        {
            return Err(Self::changed());
        }
        Ok(())
    }

    fn checksum(&self, cancel: &CancellationToken) -> Result<String> {
        match self {
            Self::Path(path, _) => sha256_file(path),
            Self::Stream { source, size, .. } => {
                let hash = sha256_source(source.as_ref(), *size, cancel)?;
                self.validate()?;
                Ok(hash)
            }
        }
    }

    fn read(&self, offset: u64, len: u64) -> Result<Vec<u8>> {
        match self {
            Self::Path(_, file) => {
                use std::io::{Read, Seek, SeekFrom};
                let mut file = lock(file)?;
                file.seek(SeekFrom::Start(offset))?;
                let mut buf = vec![0; len as usize];
                file.read_exact(&mut buf)?;
                Ok(buf)
            }
            Self::Stream { source, .. } => read_piece(source.as_ref(), offset, len),
        }
    }
}
