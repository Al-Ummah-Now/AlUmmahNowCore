//! Allowed-folder containment against a real file system: `..`, symlink escapes, handle
//! re-checks and Studio's output folder.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::Path;

use aun_agent_local::files::{MAX_CAPTION_FILE_BYTES, is_handle};
use aun_agent_local::{HandleOrigin, MediaHandleStore, OutputFolder};

fn touch(path: &Path, bytes: usize) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, vec![0u8; bytes]).unwrap();
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> bool {
    std::os::unix::fs::symlink(target, link).unwrap();
    true
}

#[cfg(windows)]
fn symlink(target: &Path, link: &Path) -> bool {
    // Creating symlinks on Windows needs Developer Mode or admin; skip when not allowed.
    let made = if target.is_dir() {
        std::os::windows::fs::symlink_dir(target, link)
    } else {
        std::os::windows::fs::symlink_file(target, link)
    };
    made.is_ok()
}

struct Fixture {
    _tmp: tempfile::TempDir,
    allowed: std::path::PathBuf,
    outside: std::path::PathBuf,
    store: MediaHandleStore,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let allowed = tmp.path().join("Recordings");
    let outside = tmp.path().join("Private");
    touch(&allowed.join("lecture.mp4"), 10);
    touch(&allowed.join("nested/deep/talk.MOV"), 10);
    touch(&allowed.join("notes.txt"), 10);
    touch(&allowed.join(".hidden.mp4"), 10);
    touch(&outside.join("secret.mp4"), 10);
    let store = MediaHandleStore::new();
    store.allow_folder(&allowed).unwrap();
    Fixture {
        _tmp: tmp,
        allowed,
        outside,
        store,
    }
}

#[test]
fn issues_opaque_handles_inside_allowed_folders() {
    let f = fixture();
    let m = f.store.issue_handle(f.allowed.join("lecture.mp4")).unwrap();
    assert!(is_handle(&m.handle));
    assert_eq!(m.file_name, "lecture.mp4");
    assert_eq!(m.size_bytes, 10);
    assert_eq!(m.origin, HandleOrigin::AllowedFolder);
    assert!(!m.handle.contains("lecture"));
    // Same file, same handle; it resolves back to the canonical path.
    let again = f.store.issue_handle(f.allowed.join("lecture.mp4")).unwrap();
    assert_eq!(again.handle, m.handle);
    assert_eq!(f.store.resolve(&m.handle).unwrap().path, m.path);
    assert_eq!(f.store.len(), 1);
}

#[test]
fn refuses_dot_dot_traversal() {
    let f = fixture();
    let sneaky = f.allowed.join("..").join("Private").join("secret.mp4");
    assert_eq!(
        f.store.issue_handle(&sneaky).unwrap_err().code(),
        "path_traversal"
    );
    let inside_but_dotted = f.allowed.join("nested").join("..").join("lecture.mp4");
    assert_eq!(
        f.store.issue_handle(&inside_but_dotted).unwrap_err().code(),
        "path_traversal"
    );
    assert_eq!(
        f.store.issue_handle("lecture.mp4").unwrap_err().code(),
        "path_traversal"
    );
    assert_eq!(
        f.store
            .register_picked(f.allowed.join("..").join("x"))
            .unwrap_err()
            .code(),
        "path_traversal"
    );
    assert_eq!(
        f.store.allow_folder(f.allowed.join("..")).unwrap_err().code(),
        "path_traversal"
    );
}

#[test]
fn refuses_files_outside_and_missing_files() {
    let f = fixture();
    assert_eq!(
        f.store
            .issue_handle(f.outside.join("secret.mp4"))
            .unwrap_err()
            .code(),
        "file_not_allowed"
    );
    assert_eq!(
        f.store
            .issue_handle(f.allowed.join("missing.mp4"))
            .unwrap_err()
            .code(),
        "not_found"
    );
    assert_eq!(
        f.store.issue_handle(f.allowed.join("nested")).unwrap_err().code(),
        "not_found"
    );
    assert_eq!(
        f.store
            .resolve("m_00000000000000000000000000000000")
            .unwrap_err()
            .code(),
        "unknown_handle"
    );
    assert_eq!(
        f.store.resolve("/etc/passwd").unwrap_err().code(),
        "unknown_handle"
    );
}

#[test]
fn refuses_symlink_escapes() {
    let f = fixture();
    let link = f.allowed.join("escape.mp4");
    if !symlink(&f.outside.join("secret.mp4"), &link) {
        return;
    }
    assert_eq!(f.store.issue_handle(&link).unwrap_err().code(), "symlink_escape");

    // A symlinked folder pointing outside is refused too, for files reached through it.
    let dir_link = f.allowed.join("linked-dir");
    assert!(symlink(&f.outside, &dir_link));
    assert_eq!(
        f.store
            .issue_handle(dir_link.join("secret.mp4"))
            .unwrap_err()
            .code(),
        "symlink_escape"
    );
    assert_eq!(
        f.store.list_media(Some(&dir_link), 100).unwrap_err().code(),
        "file_not_allowed"
    );

    // A symlink that stays inside the allowed folder is fine and resolves to the real file.
    let inner = f.allowed.join("alias.mp4");
    assert!(symlink(&f.allowed.join("lecture.mp4"), &inner));
    let m = f.store.issue_handle(&inner).unwrap();
    assert_eq!(m.file_name, "lecture.mp4");

    // Listing never surfaces the escaping links.
    let names: Vec<String> = f
        .store
        .list_media(None, 100)
        .unwrap()
        .into_iter()
        .map(|m| m.file_name)
        .collect();
    assert!(!names.iter().any(|n| n == "secret.mp4"), "{names:?}");
}

#[test]
fn a_file_swapped_for_a_symlink_after_issue_stops_resolving() {
    let f = fixture();
    let p = f.allowed.join("lecture.mp4");
    let m = f.store.issue_handle(&p).unwrap();
    fs::remove_file(&p).unwrap();
    if !symlink(&f.outside.join("secret.mp4"), &p) {
        return;
    }
    assert_eq!(f.store.resolve(&m.handle).unwrap_err().code(), "unknown_handle");
}

#[test]
fn removing_a_folder_revokes_its_handles_but_not_picked_files() {
    let f = fixture();
    let a = f.store.issue_handle(f.allowed.join("lecture.mp4")).unwrap();
    let picked = f.store.register_picked(f.outside.join("secret.mp4")).unwrap();
    assert_eq!(picked.origin, HandleOrigin::Picked);
    assert!(f.store.remove_folder(&f.allowed).unwrap());
    assert!(f.store.resolve(&a.handle).is_err());
    assert_eq!(f.store.resolve(&picked.handle).unwrap().file_name, "secret.mp4");
    f.store.clear().unwrap();
    assert!(f.store.resolve(&picked.handle).is_err());
    assert!(f.store.is_empty());
}

#[test]
fn lists_videos_only_inside_allowed_folders() {
    let f = fixture();
    let all = f.store.list_media(None, 100).unwrap();
    let mut names: Vec<_> = all.iter().map(|m| m.file_name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["lecture.mp4", "talk.MOV"]);
    assert!(all.iter().all(|m| is_handle(&m.handle)));
    assert_eq!(f.store.list_media(None, 1).unwrap().len(), 1);
    let nested = f.store.list_media(Some(&f.allowed.join("nested")), 100).unwrap();
    assert_eq!(nested.len(), 1);
    assert_eq!(
        f.store.list_media(Some(&f.outside), 100).unwrap_err().code(),
        "file_not_allowed"
    );
}

#[test]
fn caption_files_are_capped_at_1_mb() {
    let f = fixture();
    let ok = f.allowed.join("ok.srt");
    let big = f.allowed.join("big.vtt");
    touch(&ok, MAX_CAPTION_FILE_BYTES as usize);
    touch(&big, MAX_CAPTION_FILE_BYTES as usize + 1);
    let ok = f.store.issue_handle(&ok).unwrap();
    let big = f.store.issue_handle(&big).unwrap();
    assert!(f.store.resolve_caption_file(&ok.handle).is_ok());
    assert_eq!(
        f.store.resolve_caption_file(&big.handle).unwrap_err().code(),
        "captions_too_large"
    );
}

#[test]
fn outputs_stay_in_studios_folder_and_never_overwrite_foreign_files() {
    let tmp = tempfile::tempdir().unwrap();
    let out = OutputFolder::open(tmp.path().join("Al Ummah Now Studio")).unwrap();
    let p = out.output_path("export.mp4", false).unwrap();
    assert_eq!(p.parent().unwrap(), out.root());
    assert_eq!(
        out.output_path("../x.mp4", false).unwrap_err().code(),
        "output_not_allowed"
    );
    assert_eq!(
        out.output_path("a/b.mp4", false).unwrap_err().code(),
        "output_not_allowed"
    );

    // The person's own file there: never replaced.
    fs::write(out.root().join("mine.mp4"), b"x").unwrap();
    assert!(out.output_path("mine.mp4", true).is_err());
    assert!(out.output_path("mine.mp4", false).is_err());

    // Studio's earlier export: replaced only when asked.
    fs::write(&p, b"x").unwrap();
    out.mark_created(&p).unwrap();
    assert!(out.output_path("export.mp4", false).is_err());
    assert_eq!(out.output_path("export.mp4", true).unwrap(), p);
    assert!(out.mark_created(tmp.path().join("elsewhere.mp4")).is_err());
}
