//! The doc comments of what aun-ffi exports are kept in the shipped library (UniFFI metadata) and
//! in the Swift, Kotlin and C# bindings, so every brand's app carries them. They name no brand:
//! the app passes its own (`Tenant`). The crate's own `//!` docs are not exported.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::Path;

const BRAND: [&str; 2] = ["al ummah now", "alummahnow"];

fn rust_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in fs::read_dir(dir).expect("read src") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn exported_doc_comments_name_no_brand() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    let mut found = Vec::new();
    for file in files {
        let text = fs::read_to_string(&file).expect("read file");
        for (n, line) in text.lines().enumerate() {
            let line = line.trim_start();
            let doc = line.starts_with("///") || line.starts_with("#[doc");
            let lower = line.to_lowercase();
            if doc && BRAND.iter().any(|b| lower.contains(b)) {
                found.push(format!("{}:{}: {line}", file.display(), n + 1));
            }
        }
    }
    assert!(
        found.is_empty(),
        "doc comments that name a brand:\n{}",
        found.join("\n")
    );
}
