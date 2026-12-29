//! Per-upload manifests persisted as JSON (atomic replace), so the queue and every upload's
//! session, URL and offset survive app restarts (19.2 "per-file status that survives restarts").

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use aun_common::{Error, Result};
use serde::{Deserialize, Serialize};

use crate::line::Uptime;
use crate::tus::TusTarget;

/// What the user asked to upload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UploadRequest {
    pub file_path: String,
    pub title: String,
    pub description: Option<String>,
    pub mime_type: String,
    /// The channel to publish under (sent as the `channelId` header).
    pub channel_id: Option<String>,
    /// Legacy visibility for callers that have not set `visibility`.
    pub is_public: Option<bool>,
    /// When set, takes precedence over `is_public`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<aun_api::Visibility>,
    /// Save without publishing (initiate's `isDraft`); the server keeps a draft private.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_draft: bool,
    /// Upload this file again into an existing video (a failed one, or one flagged
    /// `needs_reupload`) instead of creating a new one: its first session comes from
    /// `upload/resume/{id}`, not `upload/initiate`, and the video keeps its metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reupload_video_id: Option<String>,
    /// The name of the file the person picked, when `file_path` is a copy with another name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    /// The file name the server kept for the video of `reupload_video_id`. Without the content hash of the earlier
    /// upload, only a file of the same size and this name goes on in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reupload_file_name: Option<String>,
    pub tags: Option<String>,
    pub category: Option<String>,
    /// Localised titles/descriptions, e.g. `{"ar": "…", "en": "…"}`.
    #[serde(default)]
    pub title_localized: BTreeMap<String, String>,
    #[serde(default)]
    pub description_localized: BTreeMap<String, String>,
    /// Higher runs first; FIFO within a priority.
    #[serde(default)]
    pub priority: i32,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde passes the field by reference
fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UploadState {
    Queued,
    /// Waiting for Wi-Fi / connectivity / the bandwidth schedule.
    Waiting,
    Hashing,
    Initiating,
    Uploading,
    Completing,
    Paused,
    Done,
    Failed,
    Cancelled,
}

impl UploadRequest {
    /// The name of the picked file. The fingerprint and the upload's metadata both carry it: the server takes
    /// two names for two files. One it would refuse (empty, or over 512 characters) is not sent.
    pub(crate) fn picked_name(&self) -> Option<String> {
        self.file_name
            .clone()
            .filter(|name| !name.is_empty() && name.encode_utf16().count() <= 512)
            .or_else(|| name_of(&self.file_path))
    }
}

pub(crate) fn name_of(path: &str) -> Option<String> {
    Some(Path::new(path).file_name()?.to_string_lossy().into_owned())
}

impl UploadState {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            UploadState::Done | UploadState::Failed | UploadState::Cancelled
        )
    }
}

/// Why an upload that goes on by itself does not move now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitingFor {
    /// No internet, or none that gets through to the server.
    Internet,
    /// The person uploads on Wi-Fi only and this network is not.
    Wifi,
    /// The person has to sign in again.
    SignIn,
    /// The server asked to come back later (`not_before_ms`).
    Server,
}

/// Persisted source descriptor. Legacy manifests default to a local path.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source_kind", rename_all = "snake_case")]
pub enum UploadSourceKind {
    #[default]
    Path,
    Stream {
        source_id: String,
        fingerprint: String,
    },
}

/// Everything needed to resume an upload after a restart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UploadManifest {
    pub id: String,
    /// The account that queued it; only that account's engine uploads it.
    pub account_id: String,
    pub request: UploadRequest,
    pub state: UploadState,
    #[serde(default)]
    pub source: UploadSourceKind,
    pub file_size: u64,
    /// File modification time (Unix ms) when queued: a changed file is not resumed.
    pub file_mtime_ms: i64,
    /// SHA-256 of the whole file (hex), for duplicate detection and integrity.
    pub sha256: Option<String>,
    /// SHA-256 of its first and last MiB (hex), as in the fingerprint: the server keeps it with an upload.
    #[serde(default)]
    pub ends_hash: Option<String>,
    pub video_id: Option<String>,
    pub tus_session_id: Option<String>,
    pub target: Option<TusTarget>,
    pub upload_url: Option<String>,
    pub offset: u64,
    /// The server accepted bytes of this file at some point, even if that upload was lost since.
    #[serde(default)]
    pub bytes_accepted: bool,
    /// The biggest piece to send at once (the server's recommendation).
    pub chunk_size: u64,
    /// The smallest piece the server wants; 0 when it did not say.
    #[serde(default)]
    pub min_chunk_size: u64,
    /// Breaks in a row; bytes the server accepts set it back. Decides how long the next wait is.
    pub attempts: u32,
    /// Answers in a row that no waiting explains (a 404 or 409 that stays). Only these end an upload.
    #[serde(default)]
    pub refusals: u32,
    /// The request that creates the TUS upload went out and its answer has not come: the server may
    /// have the upload, so it is asked before another is created.
    #[serde(default)]
    pub create_sent: bool,
    /// The last piece went out and its answer has not come: the server may have the whole file.
    #[serde(default)]
    pub last_piece_sent: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<WaitingFor>,
    /// The last day to finish it, `2027-01-11`: after it the server removes what it has. `None` while the server
    /// names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_by: Option<String>,
    pub last_error: Option<String>,
    /// Stable snake_case error kind (see `aun_common::Error::kind`).
    #[serde(default)]
    pub last_error_kind: Option<String>,
    /// Machine-readable server code, when supplied by the server.
    #[serde(default)]
    pub last_error_code: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    /// Earliest time to retry (Unix ms) after a backoff.
    pub not_before_ms: i64,
}

impl UploadManifest {
    /// Ready to try now, with short waits again.
    pub(crate) fn end_wait(&mut self) {
        self.attempts = 0;
        self.not_before_ms = 0;
        self.waiting_for = None;
    }

    pub(crate) fn clear_error(&mut self) {
        self.last_error = None;
        self.last_error_kind = None;
        self.last_error_code = None;
    }
}

/// Directory of `<id>.json` manifests.
#[derive(Debug, Clone)]
pub struct ManifestStore {
    dir: PathBuf,
}

impl ManifestStore {
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    fn path(&self, id: &str) -> Result<PathBuf> {
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(Error::invalid_input(format!("bad upload id {id:?}")));
        }
        Ok(self.dir.join(format!("{id}.json")))
    }

    /// The lock file an engine holds for `account_id` in this directory. Accounts get separate
    /// locks because each engine only loads and writes its own account's manifests.
    pub fn lock_path(&self, account_id: &str) -> PathBuf {
        self.dir.join(format!(".account-{}.lock", short_hash(account_id)))
    }

    /// Where the engine of `account_id` keeps what it knows about the line to `server`.
    fn line_path(&self, account_id: &str, server: &str) -> PathBuf {
        self.dir.join(format!(
            ".line-{}",
            short_hash(&format!("{account_id}\n{server}"))
        ))
    }

    pub(crate) fn uptime(&self, account_id: &str, server: &str) -> Uptime {
        std::fs::read(self.line_path(account_id, server))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// A lost or broken file only means that the line is learned again.
    pub(crate) fn save_uptime(&self, account_id: &str, server: &str, up: &Uptime) -> Result<()> {
        std::fs::write(self.line_path(account_id, server), serde_json::to_vec(up)?)?;
        Ok(())
    }

    /// Replaces the manifest atomically. The temp name is unique per write (process id plus a
    /// sequence number), so concurrent saves of one manifest never write into the same temp file.
    pub fn save(&self, m: &UploadManifest) -> Result<()> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let path = self.path(&m.id)?;
        let tmp = self.dir.join(format!(
            ".{}.{}.{}.tmp",
            m.id,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        if let Err(e) =
            std::fs::write(&tmp, serde_json::to_vec_pretty(m)?).and_then(|()| std::fs::rename(&tmp, &path))
        {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(())
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        match std::fs::remove_file(self.path(id)?) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// Every manifest on disk; unreadable files are skipped (and logged), not fatal.
    pub fn load_all(&self) -> Result<Vec<UploadManifest>> {
        let mut out = vec![];
        for entry in std::fs::read_dir(&self.dir)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            match std::fs::read(&path).map_err(Error::from).and_then(|b| {
                serde_json::from_slice::<UploadManifest>(&b).map_err(|e| Error::Storage(e.to_string()))
            }) {
                Ok(m) => out.push(m),
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "skipping unreadable upload manifest")
                }
            }
        }
        out.sort_by(|a, b| {
            b.request
                .priority
                .cmp(&a.request.priority)
                .then(a.created_at_ms.cmp(&b.created_at_ms))
        });
        Ok(out)
    }
}

fn short_hash(of: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(of.as_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// The code of the error for a file that is not there (any more).
pub const SOURCE_MISSING: &str = "source_missing";
/// The code of the error for a file that is not the one that was queued.
pub const SOURCE_CHANGED: &str = "source_changed";

/// (size, mtime ms) of a file.
pub fn file_identity(path: &Path) -> Result<(u64, i64)> {
    let md = std::fs::metadata(path).map_err(|e| Error::InvalidInput {
        code: (e.kind() == std::io::ErrorKind::NotFound).then(|| SOURCE_MISSING.into()),
        message: format!("{}: {e}", path.display()),
    })?;
    if !md.is_file() {
        return Err(Error::invalid_input(format!("{} is not a file", path.display())));
    }
    let mtime = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    Ok((md.len(), mtime))
}

/// SHA-256 of a file (hex), streamed in 1 MiB blocks.
pub fn sha256_file(path: &Path) -> Result<String> {
    use sha2::Digest;
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut h = sha2::Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_path_like_ids() {
        let dir = tempfile::tempdir().unwrap();
        let s = ManifestStore::open(dir.path()).unwrap();
        assert!(s.path("../x").is_err());
        assert!(s.path("").is_err());
        assert!(s.path("u-1_a").is_ok());
    }

    fn manifest(id: &str, offset: u64) -> UploadManifest {
        UploadManifest {
            id: id.into(),
            account_id: "u1".into(),
            request: UploadRequest {
                file_path: "/x.mp4".into(),
                title: "عنوان".into(),
                description: None,
                mime_type: "video/mp4".into(),
                channel_id: None,
                is_public: None,
                visibility: None,
                is_draft: false,
                reupload_video_id: None,
                file_name: None,
                reupload_file_name: None,
                tags: None,
                category: None,
                title_localized: BTreeMap::new(),
                description_localized: BTreeMap::new(),
                priority: 0,
            },
            state: UploadState::Uploading,
            source: UploadSourceKind::Path,
            file_size: 1 << 30,
            file_mtime_ms: 0,
            sha256: None,
            ends_hash: None,
            video_id: None,
            tus_session_id: None,
            target: None,
            upload_url: None,
            offset,
            bytes_accepted: false,
            chunk_size: 1 << 20,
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
            created_at_ms: 0,
            updated_at_ms: 0,
            not_before_ms: 0,
        }
    }

    #[test]
    fn loads_legacy_failure_without_structured_fields() {
        let mut legacy = serde_json::to_value(manifest("u-1", 0)).unwrap();
        let fields = legacy.as_object_mut().unwrap();
        fields.remove("source");
        fields.remove("bytes_accepted");
        fields.remove("last_error_kind");
        fields.remove("last_error_code");
        fields.insert("state".into(), serde_json::json!("Failed"));
        fields.insert("last_error".into(), serde_json::json!("older failure"));
        let loaded: UploadManifest = serde_json::from_value(legacy).unwrap();
        assert_eq!(loaded.state, UploadState::Failed);
        assert_eq!(loaded.source, UploadSourceKind::Path);
        assert_eq!(loaded.last_error.as_deref(), Some("older failure"));
        assert_eq!(loaded.last_error_kind, None);
        assert_eq!(loaded.last_error_code, None);
    }

    #[test]
    fn loads_legacy_upload_visibility_and_persists_explicit_visibility() {
        let mut original = manifest("u-1", 0);
        original.request.is_public = Some(false);
        let legacy = serde_json::to_value(&original).unwrap();
        assert!(legacy["request"].get("visibility").is_none());
        let mut restored: UploadManifest = serde_json::from_value(legacy).unwrap();
        assert_eq!(restored.request.is_public, Some(false));
        assert_eq!(restored.request.visibility, None);

        restored.request.visibility = Some(aun_api::Visibility::Unlisted);
        let stored = serde_json::to_value(&restored).unwrap();
        assert_eq!(stored["request"]["visibility"], "unlisted");
        assert_eq!(
            serde_json::from_value::<UploadManifest>(stored).unwrap(),
            restored
        );
    }

    #[test]
    fn loads_manifests_without_a_draft_flag_and_persists_one() {
        let original = manifest("u-1", 0);
        let legacy = serde_json::to_value(&original).unwrap();
        assert!(legacy["request"].get("is_draft").is_none());
        let mut restored: UploadManifest = serde_json::from_value(legacy).unwrap();
        assert!(!restored.request.is_draft);

        restored.request.is_draft = true;
        let stored = serde_json::to_value(&restored).unwrap();
        assert_eq!(stored["request"]["is_draft"], true);
        assert_eq!(
            serde_json::from_value::<UploadManifest>(stored).unwrap(),
            restored
        );
    }

    #[test]
    fn loads_manifests_without_a_reupload_video_and_persists_one() {
        let original = manifest("u-1", 0);
        let legacy = serde_json::to_value(&original).unwrap();
        assert!(legacy["request"].get("reupload_video_id").is_none());
        let mut restored: UploadManifest = serde_json::from_value(legacy).unwrap();
        assert_eq!(restored.request.reupload_video_id, None);

        restored.request.reupload_video_id = Some("v-failed".into());
        let stored = serde_json::to_value(&restored).unwrap();
        assert_eq!(stored["request"]["reupload_video_id"], "v-failed");
        assert_eq!(
            serde_json::from_value::<UploadManifest>(stored).unwrap(),
            restored
        );
    }

    #[test]
    fn loads_a_manifest_of_the_app_versions_before_slow_lines() {
        // Written by 0.4.0-rc.27 in the middle of an upload
        let text = r#"{"id":"up-1","account_id":"u1","request":{"file_path":"/x.mp4","title":"t","description":null,
            "mime_type":"video/mp4","channel_id":"c1","is_public":true,"tags":null,"category":null,
            "title_localized":{},"description_localized":{},"priority":0},"state":"Uploading",
            "source":{"source_kind":"path"},"file_size":200000000,"file_mtime_ms":5,"sha256":"ab","video_id":"v1",
            "tus_session_id":"s1","target":{"Proxy":{"endpoint":"https://api.example.org/api/videos/tus"}},
            "upload_url":"https://api.example.org/api/videos/tus/s1.v1","offset":67108864,"bytes_accepted":true,
            "chunk_size":67108864,"attempts":7,"last_error":"network error: timeout","last_error_kind":"network",
            "last_error_code":null,"created_at_ms":1,"updated_at_ms":2,"not_before_ms":3}"#;
        let m: UploadManifest = serde_json::from_str(text).unwrap();
        assert_eq!((m.offset, m.chunk_size, m.attempts), (67_108_864, 67_108_864, 7));
        assert_eq!(
            (m.refusals, m.create_sent, m.last_piece_sent, m.waiting_for),
            (0, false, false, None)
        );
    }

    #[test]
    fn concurrent_saves_of_one_manifest_never_tear_or_fail() {
        let dir = tempfile::tempdir().unwrap();
        let s = ManifestStore::open(dir.path()).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(64));
        let handles: Vec<_> = (0..64u64)
            .map(|i| {
                let (s, barrier) = (s.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    for j in 0..20 {
                        s.save(&manifest("u-1", i * 100 + j)).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let all = s.load_all().unwrap();
        assert_eq!(all.len(), 1);
        let last = all[0].offset;
        assert!(last % 100 == 19, "a complete final write wins, got offset {last}");
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn account_locks_are_separate_and_stable() {
        let dir = tempfile::tempdir().unwrap();
        let s = ManifestStore::open(dir.path()).unwrap();
        assert_eq!(s.lock_path("u1"), s.lock_path("u1"));
        assert_ne!(s.lock_path("u1"), s.lock_path("u2"));
        assert!(s.lock_path("../../etc").starts_with(dir.path()));
    }

    #[test]
    fn sha256_known_value() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f");
        std::fs::write(&p, b"abc").unwrap();
        assert_eq!(
            sha256_file(&p).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
