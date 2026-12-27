//! The upload engine: a persistent, prioritised queue of resumable TUS uploads with bounded
//! parallelism, a shared bandwidth cap, Wi-Fi-only mode and restart recovery.
//!
//! Rate limits (api-videos, prod): upload *sessions* are limited (15/min, 20/h, 50/day, 5
//! concurrent); TUS create + complete share a looser bucket; HEAD/PATCH are unlimited. So the
//! engine initiates a session only right before uploading it, persists the session immediately
//! and never re-initiates to retry: retries resume the same session with HEAD + PATCH.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aun_api::ApiClient;
use aun_common::lock::StoreLock;
use aun_common::platform::{AlwaysOnline, Clock, Connectivity, SystemClock};
use aun_common::{Error, Result};
use tokio_util::sync::CancellationToken;

use crate::source::{PIECE, UploadSource, UploadSourceOpener, read_piece, sha256_source};
use crate::store::{
    ManifestStore, UploadManifest, UploadRequest, UploadSourceKind, UploadState, file_identity, sha256_file,
};
use crate::throttle::Throttle;
use crate::tus::{TusClient, TusTarget};

/// Prod allows 5 concurrent upload sessions per user.
pub const MAX_PARALLEL: usize = 5;
const MIN_CHUNK: u64 = 256 * 1024;
const MAX_CHUNK: u64 = 64 * 1024 * 1024;
/// Waits before each new upload while the host keeps losing uploads it accepted no byte of, in
/// halves of `retry_base` (0, 1, 3 and 8 s by default). Its length is the number of recoveries.
const LOST_UPLOAD_WAITS: [u32; 4] = [0, 1, 3, 8];
/// How often a wait checks that the network still allows uploading.
const NETWORK_CHECK: Duration = Duration::from_millis(100);

#[derive(Debug, Clone)]
pub struct UploadConfig {
    /// Uploads running at once (1..=5).
    pub max_parallel: usize,
    /// Overrides the server's recommended chunk size.
    pub chunk_size: Option<u64>,
    pub bandwidth_bytes_per_sec: Option<u64>,
    /// Hold uploads while the network is metered.
    pub wifi_only: bool,
    /// Failed attempts before an upload is marked `Failed` (rate limiting doesn't count).
    pub max_attempts: u32,
    /// Hash files before upload (duplicate detection, integrity).
    pub compute_checksum: bool,
    /// Defaults to `<api base>/api/videos/tus`.
    pub tus_endpoint: Option<String>,
    /// Base retry backoff.
    pub retry_base: Duration,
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
        }
    }
}

/// Upload events for the UI (called from worker threads).
pub trait UploadListener: Send + Sync {
    fn on_progress(&self, id: &str, sent: u64, total: u64);
    fn on_state(&self, id: &str, state: UploadState, error: Option<&Error>);
}

struct Inner {
    api: ApiClient,
    tus: TusClient,
    store: ManifestStore,
    /// Held while the engine is open, so a second process cannot resume this account's uploads
    /// at the same time. Released when the engine is dropped, or after `shutdown()` once the last
    /// transfer has unwound, so the app can reopen the store in the same process.
    store_lock: Mutex<Option<StoreLock>>,
    account_id: String,
    cfg: Mutex<UploadConfig>,
    throttle: Arc<Throttle>,
    connectivity: Arc<dyn Connectivity>,
    clock: Arc<dyn Clock>,
    source_opener: Mutex<Option<Arc<dyn UploadSourceOpener>>>,
    uploads: Mutex<BTreeMap<String, UploadManifest>>,
    running: Mutex<HashMap<String, CancellationToken>>,
    listeners: Arc<Mutex<Vec<Arc<dyn UploadListener>>>>,
    wake: tokio::sync::Notify,
    started: AtomicBool,
    shutdown: CancellationToken,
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
        // Lock before loading: a second engine for the same account and directory (another
        // process, or a second open in this one) would resume the same TUS uploads.
        let store_lock = StoreLock::acquire(store.lock_path(&account_id))?;
        let mut uploads = BTreeMap::new();
        for mut m in store.load_all()? {
            if m.account_id != account_id {
                continue;
            }
            if matches!(
                m.state,
                UploadState::Hashing
                    | UploadState::Initiating
                    | UploadState::Uploading
                    | UploadState::Completing
                    | UploadState::Waiting
            ) {
                m.state = UploadState::Queued;
                store.save(&m)?;
            }
            uploads.insert(m.id.clone(), m);
        }
        let tus = TusClient::new(api.http().clone());
        let throttle = Arc::new(Throttle::new(cfg.bandwidth_bytes_per_sec));
        Ok(Self {
            inner: Arc::new(Inner {
                api,
                tus,
                store,
                store_lock: Mutex::new(Some(store_lock)),
                account_id,
                cfg: Mutex::new(cfg),
                throttle,
                connectivity,
                clock,
                source_opener: Mutex::default(),
                uploads: Mutex::new(uploads),
                running: Mutex::new(HashMap::new()),
                listeners: Arc::new(Mutex::new(vec![])),
                wake: tokio::sync::Notify::new(),
                started: AtomicBool::new(false),
                shutdown: CancellationToken::new(),
            }),
        })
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
            // A re-upload goes into its existing video: never initiated, its session comes from upload/resume
            video_id: request.reupload_video_id.clone(),
            request,
            tus_session_id: None,
            target: None,
            upload_url: None,
            offset: 0,
            bytes_accepted: false,
            chunk_size: 0,
            attempts: 0,
            last_error: None,
            last_error_kind: None,
            last_error_code: None,
            created_at_ms: now,
            updated_at_ms: now,
            not_before_ms: 0,
        };
        self.inner.store.save(&m)?;
        let id = m.id.clone();
        lock(&self.inner.uploads)?.insert(id.clone(), m);
        self.inner.emit_state(&id, UploadState::Queued, None);
        self.inner.wake.notify_one();
        Ok(id)
    }

    /// Every upload of this account, highest priority then oldest first.
    pub fn list(&self) -> Result<Vec<UploadManifest>> {
        let mut v: Vec<_> = lock(&self.inner.uploads)?.values().cloned().collect();
        v.sort_by(|a, b| {
            b.request
                .priority
                .cmp(&a.request.priority)
                .then(a.created_at_ms.cmp(&b.created_at_ms))
        });
        Ok(v)
    }

    pub fn get(&self, id: &str) -> Result<Option<UploadManifest>> {
        Ok(lock(&self.inner.uploads)?.get(id).cloned())
    }

    /// Uploads with the same content hash as `sha256` (duplicate detection for bulk import).
    pub fn find_by_checksum(&self, sha256: &str) -> Result<Vec<UploadManifest>> {
        Ok(lock(&self.inner.uploads)?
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
                m.not_before_ms = 0;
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
                m.attempts = 0;
                m.not_before_ms = 0;
                m.clear_error();
            }
        })?;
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
            let bearer = self.inner.api.bearer().await;
            if let Err(e) = self.inner.tus.terminate(target, bearer.as_deref(), url).await {
                tracing::debug!(error = %e, "TUS terminate failed (ignored)");
            }
        }
        self.inner.emit_state(id, UploadState::Cancelled, None);
        Ok(())
    }

    /// Forgets a finished, failed or cancelled upload.
    pub fn remove(&self, id: &str) -> Result<()> {
        let mut uploads = lock(&self.inner.uploads)?;
        match uploads.get(id) {
            Some(m) if m.state.is_terminal() => {
                self.inner.store.delete(id)?;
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

    /// Call when connectivity changes or the app returns to the foreground.
    pub fn poke(&self) {
        self.inner.wake.notify_one();
    }

    /// Starts the scheduler on the current tokio runtime (idempotent).
    pub fn start(&self) {
        if self.inner.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let inner = self.inner.clone();
        tokio::spawn(async move { inner.schedule_loop().await });
    }

    /// Stops scheduling and interrupts running transfers (they resume on the next start).
    pub fn shutdown(&self) {
        self.inner.shutdown.cancel();
        if let Ok(r) = self.inner.running.lock() {
            for t in r.values() {
                t.cancel();
            }
            if r.is_empty() {
                self.inner.release_store_lock();
            }
        }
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

enum Outcome {
    Done,
    /// Stopped by pause/cancel/shutdown: state already set.
    Interrupted,
    /// Can't run now (offline / metered with Wi-Fi only).
    Waiting,
}

impl Inner {
    /// Lets another engine open the store. Called with `running` locked and empty after
    /// shutdown, so no transfer of ours writes manifests afterwards.
    fn release_store_lock(&self) {
        if let Ok(mut l) = self.store_lock.lock() {
            l.take();
        }
    }

    fn emit_state(&self, id: &str, state: UploadState, error: Option<&Error>) {
        let ls = self.listeners.lock().map(|v| v.clone()).unwrap_or_default();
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
        let mut uploads = lock(&self.uploads)?;
        let m = uploads
            .get_mut(id)
            .ok_or_else(|| Error::not_found(format!("upload {id}")))?;
        m.bytes_accepted |= m.offset > 0; // before `f`: it may reset the offset
        f(m);
        m.bytes_accepted |= m.offset > 0;
        m.updated_at_ms = self.clock.now_ms();
        self.store.save(m)?;
        Ok(m.clone())
    }

    /// The user stops an upload: sets `state` (`Paused` or `Cancelled`) and ends its run as one
    /// step under the uploads lock, so the run cannot change the state in between, not even when
    /// a `resume` follows at once. A finished upload stays as it is; a failed one can be cancelled.
    fn stop(&self, id: &str, state: UploadState) -> Result<UploadManifest> {
        let running = lock(&self.running)?; // before `uploads`, as in `spawn_runnable`
        self.update(id, |m| {
            let failed = m.state == UploadState::Failed && state == UploadState::Cancelled;
            if m.state.is_terminal() && !failed {
                return;
            }
            m.state = state;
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
        let advanced = self.advance(id, cancel, |m| m.state = state)?.is_some();
        if advanced {
            self.emit_state(id, state, None);
        }
        Ok(advanced)
    }

    fn can_run_now(&self) -> bool {
        let net = self.connectivity.current();
        let wifi_only = self.cfg.lock().map(|c| c.wifi_only).unwrap_or(false);
        net.online && !(wifi_only && net.metered)
    }

    async fn schedule_loop(self: Arc<Self>) {
        loop {
            if self.shutdown.is_cancelled() {
                return;
            }
            if let Err(e) = self.clone().spawn_runnable() {
                tracing::warn!(error = %e, "upload scheduling failed");
            }
            tokio::select! {
                _ = self.shutdown.cancelled() => return,
                _ = self.wake.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
        }
    }

    fn spawn_runnable(self: Arc<Self>) -> Result<()> {
        let max = self.cfg.lock().map(|c| c.max_parallel).unwrap_or(1);
        let now = self.clock.now_ms();
        let can_run = self.can_run_now();
        let mut running = lock(&self.running)?;
        // Checked under `running`, which `shutdown()` also takes: nothing starts after shutdown
        // has released the store lock.
        if self.shutdown.is_cancelled() {
            return Ok(());
        }
        let candidates: Vec<String> = {
            let mut uploads = lock(&self.uploads)?;
            let mut list: Vec<&mut UploadManifest> = uploads.values_mut().collect();
            list.sort_by(|a, b| {
                b.request
                    .priority
                    .cmp(&a.request.priority)
                    .then(a.created_at_ms.cmp(&b.created_at_ms))
            });
            let mut out = vec![];
            for m in list {
                if !matches!(m.state, UploadState::Queued | UploadState::Waiting)
                    || running.contains_key(&m.id)
                {
                    continue;
                }
                if !can_run {
                    if m.state != UploadState::Waiting {
                        m.state = UploadState::Waiting;
                        self.store.save(m)?;
                    }
                    continue;
                }
                if m.not_before_ms <= now {
                    out.push(m.id.clone());
                }
            }
            out
        };
        for id in candidates {
            if running.len() >= max {
                break;
            }
            let token = self.shutdown.child_token();
            running.insert(id.clone(), token.clone());
            let inner = self.clone();
            tokio::spawn(async move {
                inner.clone().run_one(&id, token).await;
                if let Ok(mut r) = inner.running.lock() {
                    r.remove(&id);
                    if r.is_empty() && inner.shutdown.is_cancelled() {
                        inner.release_store_lock();
                    }
                }
                inner.wake.notify_one();
            });
        }
        Ok(())
    }

    async fn run_one(self: Arc<Self>, id: &str, cancel: CancellationToken) {
        match self.process(id, &cancel).await {
            Ok(Outcome::Done) | Ok(Outcome::Interrupted) => {}
            Ok(Outcome::Waiting) => {
                let _ = self.set_state(id, &cancel, UploadState::Waiting);
            }
            Err(e) => self.handle_error(id, &cancel, e),
        }
    }

    fn handle_error(&self, id: &str, cancel: &CancellationToken, e: Error) {
        let (max_attempts, base) = self
            .cfg
            .lock()
            .map(|c| (c.max_attempts, c.retry_base))
            .unwrap_or((8, Duration::from_secs(2)));
        let now = self.clock.now_ms();
        let result = self.advance(id, cancel, |m| {
            m.last_error = Some(e.to_string());
            m.last_error_kind = Some(e.kind().into());
            m.last_error_code = e.code().map(str::to_owned);
            match &e {
                Error::RateLimited { retry_after } => {
                    let wait = retry_after.unwrap_or(Duration::from_secs(60));
                    m.state = UploadState::Queued;
                    m.not_before_ms = now + wait.as_millis() as i64;
                }
                e if Self::resume_refused(e) || Self::reupload_refused(m, e) => {
                    m.state = UploadState::Failed;
                }
                e if e.is_retryable() || matches!(e, Error::Conflict { .. }) => {
                    m.attempts += 1;
                    if m.attempts >= max_attempts {
                        m.state = UploadState::Failed;
                    } else {
                        let exp = base
                            .saturating_mul(1u32 << m.attempts.min(10))
                            .min(Duration::from_secs(15 * 60));
                        m.state = UploadState::Queued;
                        m.not_before_ms = now + exp.as_millis() as i64;
                    }
                }
                _ => m.state = UploadState::Failed,
            }
        });
        if let Ok(Some(m)) = result {
            self.emit_state(id, m.state, Some(&e));
        }
    }

    fn snapshot(&self, id: &str) -> Result<UploadManifest> {
        lock(&self.uploads)?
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
            if !self.set_state(id, cancel, UploadState::Hashing)? {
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
        if m.video_id.is_none() {
            if !self.set_state(id, cancel, UploadState::Initiating)? {
                return Ok(Outcome::Interrupted);
            }
            let fingerprint = {
                let source = source.clone();
                let path = m.request.file_path;
                let token = cancel.clone();
                blocking(move || {
                    let fp = crate::fingerprint::fingerprint(
                        Path::new(&path),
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
            self.initiate(id, fingerprint).await?;
        } else if m.target.is_none() {
            // A re-upload into an existing video: its first session comes from upload/resume
            if !self.set_state(id, cancel, UploadState::Initiating)? {
                return Ok(Outcome::Interrupted);
            }
            self.reauthorise(id).await?;
        }

        // 3. TUS transfer
        if !self.set_state(id, cancel, UploadState::Uploading)? {
            return Ok(Outcome::Interrupted);
        }
        match self.transfer(id, &source, cancel).await? {
            Outcome::Done => {}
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
        self.api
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
        // The server has the video, so a pause (or shutdown) during the request changes nothing.
        // A cancel stays: the user was told the upload is cancelled.
        let m = self.update(id, |m| {
            if !m.state.is_terminal() {
                m.state = UploadState::Done;
                m.clear_error();
            }
        })?;
        if m.state != UploadState::Done {
            return Ok(Outcome::Interrupted);
        }
        self.emit_state(id, UploadState::Done, None);
        Ok(Outcome::Done)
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
        self.update(id, |m| {
            m.video_id = Some(res.video_id);
            m.tus_session_id = Some(res.tus_session_id);
            m.target = Some(TusTarget::Proxy { endpoint });
            m.chunk_size = chunk;
            m.upload_url = None;
            m.offset = 0;
        })?;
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
            .unwrap_or_else(|| format!("{}/api/videos/tus", self.api.config().base_url))
    }

    fn chunk_size(&self, server: u64) -> u64 {
        let over = self.cfg.lock().ok().and_then(|c| c.chunk_size);
        over.unwrap_or(if server > 0 { server } else { 5 * 1024 * 1024 })
            .clamp(MIN_CHUNK, MAX_CHUNK)
    }

    /// The proxy answered 404/410 (its session or upload is gone): ask `upload/resume` for a new
    /// proxy session. When the server still holds the earlier upload of this same file, continue
    /// it at `{tus}/{tusUploadId}` from the server's offset; otherwise create a new upload with the
    /// new session. Every request goes through the proxy with the bearer token.
    async fn reauthorise(&self, id: &str) -> Result<()> {
        let m = self.snapshot(id)?;
        let video_id = m
            .video_id
            .clone()
            .ok_or_else(|| Error::Internal("no video id".into()))?;
        let r = self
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
        let same_file = r
            .tus_upload_file_size
            .is_none_or(|size| size as u64 == m.file_size);
        let upload_url = match r.tus_upload_id.filter(|u| same_file && !u.is_empty()) {
            Some(u) => {
                let encoded = aun_api::client::encode_path(&u)?;
                Some(format!("{}/{}", endpoint.trim_end_matches('/'), encoded))
            }
            None => None,
        };
        let chunk = self.chunk_size(r.chunk_size as u64);
        self.update(id, |m| {
            m.target = Some(TusTarget::Proxy { endpoint });
            m.tus_session_id = Some(r.tus_session_id);
            m.upload_url = upload_url;
            m.offset = 0;
            m.chunk_size = chunk;
        })?;
        Ok(())
    }

    fn metadata(m: &UploadManifest) -> BTreeMap<String, String> {
        let mut meta = BTreeMap::new();
        let filename = Path::new(&m.request.file_path)
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_else(|| "video".into());
        meta.insert("filename".into(), filename);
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
        loop {
            match self.transfer_once(id, source, cancel).await {
                // 404/410: the proxy session (or direct authorisation) or the upload is gone. Once
                // per run after the server accepted bytes; a few times, with growing waits, before
                // that: the video host can answer 201 to a create and then not know the upload.
                Err(TransferError::Tus(
                    error @ (Error::NotFound { .. } | Error::Http { status: 410, .. }),
                )) => {
                    let m = self.snapshot(id)?;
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
                    let gone = m.upload_url;
                    // Before the wait: a deleted, finished or foreign video is refused here at once
                    self.reauthorise(id).await?;
                    // The server still names the upload that just answered 404/410 (its bytes were
                    // lost, e.g. a video flagged needs_reupload): start a new one with the new session
                    if gone.is_some() && self.snapshot(id)?.upload_url == gone {
                        self.update(id, |m| m.upload_url = None)?;
                    }
                    if let Some(stopped) = self.wait_to_recover(id, wait, cancel).await {
                        return Ok(stopped);
                    }
                }
                Err(TransferError::Tus(Error::Unauthorized { .. } | Error::Forbidden { .. }))
                    if !refreshed =>
                {
                    refreshed = true;
                    let direct = matches!(self.snapshot(id)?.target, Some(TusTarget::Direct { .. }));
                    if direct {
                        self.reauthorise(id).await?; // signature expired
                    } else {
                        self.api.refresh_bearer().await?;
                    }
                }
                Ok(outcome) => return Ok(outcome),
                Err(TransferError::Tus(error) | TransferError::Local(error)) => return Err(error),
            }
        }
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
    ) -> std::result::Result<Outcome, TransferError> {
        let m = self.snapshot(id)?;
        let target = m
            .target
            .clone()
            .ok_or_else(|| Error::Internal("no TUS target".into()))?;
        let bearer = self.api.bearer().await;
        let size = m.file_size;

        let upload_url = match &m.upload_url {
            Some(u) => {
                // Resync with the server: it is the source of truth for the offset.
                let off = self
                    .tus
                    .offset(&target, bearer.as_deref(), u)
                    .await
                    .map_err(TransferError::Tus)?;
                self.update(id, |m| m.offset = off.min(size))?;
                u.clone()
            }
            None => {
                let url = self
                    .tus
                    .create(&target, bearer.as_deref(), size, &Self::metadata(&m))
                    .await
                    .map_err(TransferError::Tus)?;
                self.update(id, |m| {
                    m.upload_url = Some(url.clone());
                    m.offset = 0;
                })?;
                url
            }
        };

        let mut offset = self.snapshot(id)?.offset;
        self.emit_progress(id, offset, size);
        while offset < size {
            if self.interrupted(id, cancel) {
                return Ok(Outcome::Interrupted);
            }
            if !self.can_run_now() {
                return Ok(Outcome::Waiting);
            }
            source.validate_stream().await?;
            let chunk = self.snapshot(id)?.chunk_size.max(MIN_CHUNK);
            let len = chunk.min(size - offset);
            let read_error = Arc::new(Mutex::new(None));
            let body = self.chunk_body(
                &m,
                source.clone(),
                offset..offset + len,
                cancel.clone(),
                read_error.clone(),
            );
            let bearer = self.api.bearer().await;
            let result = self
                .tus
                .patch(&target, bearer.as_deref(), &upload_url, offset, body, len)
                .await;
            if let Some(error) = lock(&read_error)?.take() {
                return Err(TransferError::Local(error));
            }
            match result {
                Ok(new_offset) => {
                    offset = new_offset.min(size);
                    self.update(id, |m| m.offset = offset)?;
                    self.emit_progress(id, offset, size);
                }
                Err(Error::Conflict { .. }) => {
                    offset = self
                        .tus
                        .offset(&target, bearer.as_deref(), &upload_url)
                        .await
                        .map_err(TransferError::Tus)?
                        .min(size);
                    self.update(id, |m| m.offset = offset)?;
                }
                Err(e) if cancel.is_cancelled() => {
                    tracing::debug!(error = %e, "PATCH interrupted");
                    return Ok(Outcome::Interrupted);
                }
                Err(e) => return Err(TransferError::Tus(e)),
            }
            source.validate_stream().await?;
        }
        Ok(Outcome::Done)
    }

    /// Streams bounded pieces through the bandwidth cap and reports progress.
    fn chunk_body(
        &self,
        manifest: &UploadManifest,
        source: OpenSource,
        range: std::ops::Range<u64>,
        cancel: CancellationToken,
        read_error: Arc<Mutex<Option<Error>>>,
    ) -> reqwest::Body {
        let id = manifest.id.clone();
        let total = manifest.file_size;
        let throttle = self.throttle.clone();
        let listeners = self.listeners.clone();
        let stream = futures_util::stream::try_unfold(range, move |mut range| {
            let (source, cancel, throttle, listeners, id, read_error) = (
                source.clone(),
                cancel.clone(),
                throttle.clone(),
                listeners.clone(),
                id.clone(),
                read_error.clone(),
            );
            async move {
                if range.is_empty() {
                    return Ok(None);
                }
                if cancel.is_cancelled() {
                    return Err(std::io::Error::other("cancelled"));
                }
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
                range.start += buf.len() as u64;
                for listener in listeners.lock().map(|v| v.clone()).unwrap_or_default() {
                    listener.on_progress(&id, range.start, total);
                }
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
        Error::invalid_input("the upload source changed since it was queued; add it again".into())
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
