//! Which files an agent may use (AUN-AGENTS-LOCAL §4.2 item 5, `AGT-D19`).
//!
//! - Agents read only files the person picked in Studio, or files inside folders the person
//!   allowed in Settings. Both come back as **opaque, session-scoped handles** (`m_<32 hex>`), so
//!   an agent never passes a raw OS path to Studio.
//! - Paths are canonicalised; `..` is refused outright, and a symlink that leads out of an
//!   allowed folder is refused.
//! - Outputs go only to Studio's own folder, under a plain file name, and never overwrite a file
//!   Studio didn't create.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use crate::error::{AgentLocalError, Result};

/// `studio_captions_file import`: caption files are at most 1 MB (`captions_too_large`).
pub const MAX_CAPTION_FILE_BYTES: u64 = 1024 * 1024;
/// `studio_thumbnail_from_frame`: at least 320×180.
pub const THUMBNAIL_MIN_WIDTH: u32 = 320;
pub const THUMBNAIL_MIN_HEIGHT: u32 = 180;
/// `studio_thumbnail_from_frame`: at most 2 MB.
pub const THUMBNAIL_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// Output names are at most this many characters.
pub const MAX_OUTPUT_NAME_CHARS: usize = 120;
/// `studio_list_media` looks this many folders deep under an allowed folder.
pub const LIST_MAX_DEPTH: usize = 4;

/// File extensions `studio_list_media` treats as video.
pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mov", "mkv", "webm", "avi", "wmv", "mpg", "mpeg", "mts", "m2ts", "ts", "3gp",
];

/// Checks a thumbnail before upload: at least 320×180 and at most 2 MB.
pub fn validate_thumbnail(width: u32, height: u32, size_bytes: u64) -> Result<()> {
    if width < THUMBNAIL_MIN_WIDTH || height < THUMBNAIL_MIN_HEIGHT {
        return Err(AgentLocalError::ThumbnailTooSmall { width, height });
    }
    if size_bytes > THUMBNAIL_MAX_BYTES {
        return Err(AgentLocalError::ThumbnailTooLarge(size_bytes));
    }
    Ok(())
}

/// Checks a caption file size (≤ 1 MB).
pub fn validate_caption_size(size_bytes: u64) -> Result<()> {
    if size_bytes > MAX_CAPTION_FILE_BYTES {
        Err(AgentLocalError::CaptionsTooLarge(size_bytes))
    } else {
        Ok(())
    }
}

/// How a handle's file was reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandleOrigin {
    /// Inside a folder the person allowed in Settings; re-checked on every use.
    AllowedFolder,
    /// Picked by the person in Studio's file picker.
    Picked,
}

/// A file behind a handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaFile {
    pub handle: String,
    /// The canonical path. Studio uses it; it is never sent to the agent.
    pub path: PathBuf,
    pub file_name: String,
    pub size_bytes: u64,
    /// Last modified time, Unix ms (0 when unknown).
    pub modified_ms: i64,
    pub origin: HandleOrigin,
}

#[derive(Debug, Clone)]
struct Root {
    /// As the person allowed it (used to tell a symlink escape from an unrelated path).
    given: PathBuf,
    canonical: PathBuf,
}

#[derive(Debug, Default)]
struct Inner {
    roots: Vec<Root>,
    handles: HashMap<String, (PathBuf, HandleOrigin)>,
    by_path: HashMap<PathBuf, String>,
}

/// The allowed folders and the handles issued in one agent session. Drop it (or [`Self::clear`])
/// when the session ends so its handles stop working.
#[derive(Debug, Default)]
pub struct MediaHandleStore {
    inner: Mutex<Inner>,
}

fn has_traversal(path: &Path) -> bool {
    !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
}

fn canonical(path: &Path) -> Result<PathBuf> {
    fs::canonicalize(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => AgentLocalError::NotFound(path.display().to_string()),
        _ => AgentLocalError::Storage(format!("{}: {e}", path.display())),
    })
}

fn new_handle() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| AgentLocalError::Storage(format!("OS random source: {e}")))?;
    let mut s = String::with_capacity(34);
    s.push_str("m_");
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    Ok(s)
}

/// Whether `s` has the handle shape (`m_` + 32 lowercase hex).
pub fn is_handle(s: &str) -> bool {
    s.len() == 34
        && s.starts_with("m_")
        && s[2..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn modified_ms(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64)
}

impl MediaHandleStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Inner>> {
        self.inner
            .lock()
            .map_err(|_| AgentLocalError::Storage("media handle store poisoned".into()))
    }

    /// Allows a folder the person chose in Settings. Returns its canonical path.
    pub fn allow_folder(&self, folder: impl AsRef<Path>) -> Result<PathBuf> {
        let given = folder.as_ref();
        if has_traversal(given) {
            return Err(AgentLocalError::PathTraversal(given.display().to_string()));
        }
        let canonical = canonical(given)?;
        if !canonical.is_dir() {
            return Err(AgentLocalError::NotFound(format!(
                "{} is not a folder",
                given.display()
            )));
        }
        let mut inner = self.lock()?;
        if !inner.roots.iter().any(|r| r.canonical == canonical) {
            inner.roots.push(Root {
                given: given.to_path_buf(),
                canonical: canonical.clone(),
            });
        }
        Ok(canonical)
    }

    /// Stops allowing a folder. Handles issued from it stop resolving unless another allowed
    /// folder still contains their file.
    pub fn remove_folder(&self, folder: impl AsRef<Path>) -> Result<bool> {
        let given = folder.as_ref();
        let canonical = fs::canonicalize(given).ok();
        let mut inner = self.lock()?;
        let before = inner.roots.len();
        inner
            .roots
            .retain(|r| r.given != given && Some(&r.canonical) != canonical.as_ref());
        let removed = inner.roots.len() != before;
        if removed {
            let roots = inner.roots.clone();
            let gone: Vec<(String, PathBuf)> = inner
                .handles
                .iter()
                .filter(|(_, (p, o))| {
                    *o == HandleOrigin::AllowedFolder && !roots.iter().any(|r| p.starts_with(&r.canonical))
                })
                .map(|(h, (p, _))| (h.clone(), p.clone()))
                .collect();
            for (h, p) in gone {
                inner.handles.remove(&h);
                inner.by_path.remove(&p);
            }
        }
        Ok(removed)
    }

    /// The canonical allowed folders.
    pub fn allowed_folders(&self) -> Result<Vec<PathBuf>> {
        Ok(self.lock()?.roots.iter().map(|r| r.canonical.clone()).collect())
    }

    /// Resolves `path` to a canonical regular file inside an allowed folder.
    ///
    /// - `..`/`.` components and relative paths: [`AgentLocalError::PathTraversal`].
    /// - Missing file, or not a regular file: [`AgentLocalError::NotFound`].
    /// - A path under an allowed folder whose target (through a symlink) is outside every
    ///   allowed folder: [`AgentLocalError::SymlinkEscape`].
    /// - Anything else outside: [`AgentLocalError::FileNotAllowed`].
    pub fn resolve_allowed_path(&self, path: impl AsRef<Path>) -> Result<PathBuf> {
        let path = path.as_ref();
        if has_traversal(path) {
            return Err(AgentLocalError::PathTraversal(path.display().to_string()));
        }
        let roots = self.lock()?.roots.clone();
        let target = canonical(path)?;
        if roots.iter().any(|r| target.starts_with(&r.canonical)) {
            if !target.is_file() {
                return Err(AgentLocalError::NotFound(format!(
                    "{} is not a file",
                    path.display()
                )));
            }
            return Ok(target);
        }
        let parent_inside = path
            .parent()
            .and_then(|p| fs::canonicalize(p).ok())
            .is_some_and(|p| roots.iter().any(|r| p.starts_with(&r.canonical)));
        let lexically_inside = roots
            .iter()
            .any(|r| path.starts_with(&r.given) || path.starts_with(&r.canonical));
        if parent_inside || lexically_inside {
            Err(AgentLocalError::SymlinkEscape(path.display().to_string()))
        } else {
            Err(AgentLocalError::FileNotAllowed(path.display().to_string()))
        }
    }

    fn insert(&self, path: PathBuf, origin: HandleOrigin) -> Result<MediaFile> {
        let meta = fs::metadata(&path)?;
        let mut inner = self.lock()?;
        let handle = match inner.by_path.get(&path) {
            Some(h) => {
                let h = h.clone();
                // Picking a file keeps it usable even if its folder is later removed.
                if origin == HandleOrigin::Picked
                    && let Some(entry) = inner.handles.get_mut(&h)
                {
                    entry.1 = HandleOrigin::Picked;
                }
                h
            }
            None => {
                let h = new_handle()?;
                inner.handles.insert(h.clone(), (path.clone(), origin));
                inner.by_path.insert(path.clone(), h.clone());
                h
            }
        };
        let origin = inner.handles.get(&handle).map_or(origin, |e| e.1);
        Ok(MediaFile {
            file_name: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            handle,
            path,
            size_bytes: meta.len(),
            modified_ms: modified_ms(&meta),
            origin,
        })
    }

    /// Issues (or returns the existing) handle for a file inside an allowed folder.
    pub fn issue_handle(&self, path: impl AsRef<Path>) -> Result<MediaFile> {
        let canonical = self.resolve_allowed_path(path)?;
        self.insert(canonical, HandleOrigin::AllowedFolder)
    }

    /// Issues a handle for a file the person picked in Studio's own picker (no folder check; the
    /// pick is the consent). The path must still be absolute, `..`-free and a regular file.
    pub fn register_picked(&self, path: impl AsRef<Path>) -> Result<MediaFile> {
        let path = path.as_ref();
        if has_traversal(path) {
            return Err(AgentLocalError::PathTraversal(path.display().to_string()));
        }
        let canonical = canonical(path)?;
        if !canonical.is_file() {
            return Err(AgentLocalError::NotFound(format!(
                "{} is not a file",
                path.display()
            )));
        }
        self.insert(canonical, HandleOrigin::Picked)
    }

    /// The file behind a handle, re-checked now: it must still exist at the same canonical path
    /// (a file swapped for a symlink since is refused) and, unless picked, still be inside an
    /// allowed folder.
    pub fn resolve(&self, handle: &str) -> Result<MediaFile> {
        let unknown = || AgentLocalError::UnknownHandle(handle.to_owned());
        if !is_handle(handle) {
            return Err(unknown());
        }
        let (path, origin) = self.lock()?.handles.get(handle).cloned().ok_or_else(unknown)?;
        let now = fs::canonicalize(&path).map_err(|_| unknown())?;
        if now != path || !now.is_file() {
            return Err(unknown());
        }
        if origin == HandleOrigin::AllowedFolder {
            let roots = self.lock()?.roots.clone();
            if !roots.iter().any(|r| now.starts_with(&r.canonical)) {
                return Err(AgentLocalError::FileNotAllowed(handle.to_owned()));
            }
        }
        self.insert(now, origin)
    }

    /// A caption file behind a handle, at most 1 MB.
    pub fn resolve_caption_file(&self, handle: &str) -> Result<MediaFile> {
        let f = self.resolve(handle)?;
        validate_caption_size(f.size_bytes)?;
        Ok(f)
    }

    /// Lists video files under `folder` (an allowed folder or a folder inside one), or under
    /// every allowed folder when `None`, as handles. Looks [`LIST_MAX_DEPTH`] folders deep,
    /// skips hidden entries and symlinked folders, keeps symlinked files only when their target
    /// is inside an allowed folder, and stops at `max` files. Sorted by path.
    pub fn list_media(&self, folder: Option<&Path>, max: usize) -> Result<Vec<MediaFile>> {
        let roots = self.lock()?.roots.clone();
        let starts: Vec<PathBuf> = match folder {
            None => roots.iter().map(|r| r.canonical.clone()).collect(),
            Some(f) => {
                if has_traversal(f) {
                    return Err(AgentLocalError::PathTraversal(f.display().to_string()));
                }
                let c = canonical(f)?;
                if !roots.iter().any(|r| c.starts_with(&r.canonical)) {
                    return Err(AgentLocalError::FileNotAllowed(f.display().to_string()));
                }
                vec![c]
            }
        };
        let mut found = Vec::new();
        for start in starts {
            self.walk(&start, 0, max, &roots, &mut found)?;
        }
        found.sort();
        found.dedup();
        found.truncate(max);
        found
            .into_iter()
            .map(|p| self.insert(p, HandleOrigin::AllowedFolder))
            .collect()
    }

    fn walk(
        &self,
        dir: &Path,
        depth: usize,
        max: usize,
        roots: &[Root],
        out: &mut Vec<PathBuf>,
    ) -> Result<()> {
        let Ok(entries) = fs::read_dir(dir) else {
            return Ok(());
        };
        let mut entries: Vec<_> = entries.filter_map(std::result::Result::ok).collect();
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            if out.len() >= max {
                return Ok(());
            }
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let Ok(ft) = entry.file_type() else { continue };
            let path = entry.path();
            if ft.is_dir() {
                if depth < LIST_MAX_DEPTH {
                    self.walk(&path, depth + 1, max, roots, out)?;
                }
                continue;
            }
            let is_video = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| VIDEO_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()));
            if !is_video {
                continue;
            }
            // Regular files and symlinks alike: keep only targets that are files inside a root.
            let Ok(target) = fs::canonicalize(&path) else {
                continue;
            };
            if target.is_file() && roots.iter().any(|r| target.starts_with(&r.canonical)) {
                out.push(target);
            }
        }
        Ok(())
    }

    /// Number of live handles.
    pub fn len(&self) -> usize {
        self.lock().map_or(0, |i| i.handles.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Forgets every handle (session ended). Allowed folders stay.
    pub fn clear(&self) -> Result<()> {
        let mut inner = self.lock()?;
        inner.handles.clear();
        inner.by_path.clear();
        Ok(())
    }
}

/// Whether `name` is a plain file name safe on Windows, macOS and Linux: no separators,
/// reserved characters, control characters, leading dot, trailing dot or space, or Windows
/// device name, and at most [`MAX_OUTPUT_NAME_CHARS`] characters.
pub fn is_valid_output_name(name: &str) -> bool {
    let n = name.chars().count();
    if n == 0 || n > MAX_OUTPUT_NAME_CHARS || name.starts_with('.') || name.ends_with(['.', ' ']) {
        return false;
    }
    if name.chars().any(|c| {
        c.is_control() || "/\\:*?\"<>|".contains(c) || aun_common::agent_marker::is_invisible_or_bidi(c)
    }) {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit());
    !reserved
}

/// Studio's own output folder (`~/Movies/Al Ummah Now Studio` and the like). Tools write only
/// here, and never over a file Studio didn't create.
#[derive(Debug)]
pub struct OutputFolder {
    root: PathBuf,
    created: Mutex<HashSet<PathBuf>>,
}

impl OutputFolder {
    /// Opens (creating if needed) the output folder.
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref();
        if has_traversal(root) {
            return Err(AgentLocalError::PathTraversal(root.display().to_string()));
        }
        fs::create_dir_all(root)?;
        Ok(Self {
            root: canonical(root)?,
            created: Mutex::new(HashSet::new()),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The path to write `name` to. An existing entry is refused unless `overwrite` is set
    /// **and** Studio created it (see [`Self::mark_created`]); a symlink is always refused.
    pub fn output_path(&self, name: &str, overwrite: bool) -> Result<PathBuf> {
        if !is_valid_output_name(name) {
            return Err(AgentLocalError::OutputNotAllowed(format!(
                "{name:?} is not a plain file name"
            )));
        }
        let path = self.root.join(name);
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(path),
            Err(e) => Err(e.into()),
            Ok(meta) => {
                let ours = self
                    .created
                    .lock()
                    .map_err(|_| AgentLocalError::Storage("output folder poisoned".into()))?
                    .contains(&path);
                if !overwrite {
                    Err(AgentLocalError::OutputNotAllowed(format!(
                        "{name} already exists"
                    )))
                } else if !meta.file_type().is_file() || !ours {
                    Err(AgentLocalError::OutputNotAllowed(format!(
                        "{name} was not created by Studio"
                    )))
                } else {
                    Ok(path)
                }
            }
        }
    }

    /// Records that Studio wrote `path` (so a later export may replace it). Apps may seed this
    /// from their own records at start-up.
    pub fn mark_created(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        if path.parent() != Some(self.root.as_path()) {
            return Err(AgentLocalError::OutputNotAllowed(path.display().to_string()));
        }
        self.created
            .lock()
            .map_err(|_| AgentLocalError::Storage("output folder poisoned".into()))?
            .insert(path.to_path_buf());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handle_shape() {
        let h = new_handle().unwrap();
        assert!(is_handle(&h), "{h}");
        assert_ne!(h, new_handle().unwrap());
        assert!(!is_handle("m_ABC"));
        assert!(!is_handle(&format!("x_{}", "a".repeat(32))));
    }

    #[test]
    fn limits() {
        assert!(validate_thumbnail(320, 180, THUMBNAIL_MAX_BYTES).is_ok());
        assert_eq!(
            validate_thumbnail(319, 180, 1).unwrap_err().code(),
            "thumbnail_too_small"
        );
        assert_eq!(
            validate_thumbnail(1280, 179, 1).unwrap_err().code(),
            "thumbnail_too_small"
        );
        assert_eq!(
            validate_thumbnail(1280, 720, THUMBNAIL_MAX_BYTES + 1)
                .unwrap_err()
                .code(),
            "thumbnail_too_large"
        );
        assert!(validate_caption_size(MAX_CAPTION_FILE_BYTES).is_ok());
        assert_eq!(
            validate_caption_size(MAX_CAPTION_FILE_BYTES + 1)
                .unwrap_err()
                .code(),
            "captions_too_large"
        );
    }

    #[test]
    fn output_names() {
        for ok in ["lecture.mp4", "درس الجمعة.mp4", "a b (1).srt"] {
            assert!(is_valid_output_name(ok), "{ok}");
        }
        for bad in [
            "",
            ".hidden",
            "../x.mp4",
            "a/b.mp4",
            "a\\b.mp4",
            "C:x",
            "x.mp4.",
            "x ",
            "CON",
            "nul.txt",
            "com1.mp4",
            "a\nb",
            "a\u{202E}4pm.exe",
        ] {
            assert!(!is_valid_output_name(bad), "{bad:?}");
        }
        assert!(!is_valid_output_name(&"x".repeat(121)));
    }
}
