//! The browser-compatible upload claim fingerprint.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use aun_api::{
    ApiClient, PostUploadBatchInitiateEndpointBody, PostUploadBatchInitiateEndpointBodyVideosItemFingerprint,
    PostUploadBatchInitiateEndpointParams, PostUploadBatchInitiateEndpointResponse,
    PostUploadInitiateEndpointBodyFingerprint,
};
use aun_common::{Error, Result};
use sha2::{Digest, Sha256};

use crate::source::PIECE;
use crate::store::{file_identity, name_of};

const MIB: u64 = 1024 * 1024;

pub(crate) fn fingerprint(
    name: Option<String>,
    size: u64,
    modified_ms: i64,
    mut read: impl FnMut(u64, u64) -> Result<Vec<u8>>,
) -> Result<PostUploadInitiateEndpointBodyFingerprint> {
    let name = name.ok_or_else(|| Error::invalid_input("missing upload filename".into()))?;
    let wire_size = i64::try_from(size).map_err(|_| Error::invalid_input("upload is too large".into()))?;
    if wire_size == 0 {
        return Err(Error::invalid_input("file is empty".into()));
    }

    let mut hash = Sha256::new();
    let ranges = if size <= 2 * MIB {
        [0..size, size..size]
    } else {
        [0..MIB, size - MIB..size]
    };
    for range in ranges {
        let mut offset = range.start;
        while offset < range.end {
            let len = (range.end - offset).min(PIECE);
            let bytes = read(offset, len)?;
            if bytes.is_empty() || bytes.len() as u64 > len {
                return Err(Error::invalid_input(
                    "upload source returned an invalid read length".into(),
                ));
            }
            offset += bytes.len() as u64;
            hash.update(bytes);
        }
    }
    Ok(PostUploadInitiateEndpointBodyFingerprint {
        name,
        size: wire_size,
        last_modified: modified_ms.max(0),
        hash: hash.finalize().iter().map(|b| format!("{b:02x}")).collect(),
    })
}

/// Initiates a server batch with one local path per video, in body order.
fn fingerprint_of(
    path: &Path,
    size: u64,
    modified_ms: i64,
) -> Result<PostUploadInitiateEndpointBodyFingerprint> {
    let mut file = std::fs::File::open(path)?;
    fingerprint(
        name_of(&path.to_string_lossy()),
        size,
        modified_ms,
        |offset, len| {
            file.seek(SeekFrom::Start(offset))?;
            let mut bytes = vec![0; len as usize];
            file.read_exact(&mut bytes)?;
            Ok(bytes)
        },
    )
}

/// SHA-256 of the first and last MiB of a file (hex), as in its fingerprint.
pub(crate) fn ends_hash(path: &Path, size: u64) -> Result<String> {
    Ok(fingerprint_of(path, size, 0)?.hash)
}

/// File sizes and fingerprints come from the local files. Other upload metadata comes from the body.
pub async fn initiate_batch(
    api: &ApiClient,
    params: &PostUploadBatchInitiateEndpointParams,
    mut body: PostUploadBatchInitiateEndpointBody,
    paths: Vec<std::path::PathBuf>,
) -> Result<PostUploadBatchInitiateEndpointResponse> {
    if !(1..=15).contains(&paths.len()) || paths.len() != body.videos.len() {
        return Err(Error::invalid_input(
            "batch initiate needs one path for each of 1 to 15 videos".into(),
        ));
    }
    let body = tokio::task::spawn_blocking(move || -> Result<_> {
        for (video, path) in body.videos.iter_mut().zip(paths) {
            let (size, modified_ms) = file_identity(&path)?;
            let fp = fingerprint_of(&path, size, modified_ms)?;
            if file_identity(&path)? != (size, modified_ms) {
                return Err(Error::invalid_input(
                    "upload file changed while computing its fingerprint".into(),
                ));
            }
            video.file_size = size as f64;
            video.fingerprint = Some(PostUploadBatchInitiateEndpointBodyVideosItemFingerprint {
                name: fp.name,
                size: fp.size,
                last_modified: fp.last_modified,
                hash: fp.hash,
            });
        }
        Ok(body)
    })
    .await
    .map_err(|e| Error::Internal(e.to_string()))??;
    api.post_upload_batch_initiate_endpoint(params, &body).await
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn fingerprints_match_web_typescript_vectors() {
        // Generated with computeFileFingerprint in apps/web/src/lib/upload/fingerprint.ts
        // using File(Uint8Array.from({ length: size }, (_, i) => i % 251)).
        let vectors = [
            (
                3,
                "ae4b3280e56e2faf83f414a6e3dabe9d5fbe18976544c05fed121accb85b53fc",
            ),
            (
                2 * MIB - 1,
                "efce3efcbba94299b27237589f84eac495e51e03a1d600024d465c9bbf253740",
            ),
            (
                2 * MIB,
                "1e075c8d478ad21844e33e830a695ef03a4d2488b69ee275bd8947618bb1be1e",
            ),
            (
                2 * MIB + 1,
                "a2a0582e4e340753aad3fe41c5698d51c28872139270c14db322b1e5765f11d5",
            ),
            (
                3 * MIB + 17,
                "5e9ae2baa3fc9de4c240b49d00fbac6b48ba2176121fc5e24aa8f49b06b4779f",
            ),
        ];
        for (size, hash) in vectors {
            let fp = fingerprint(
                Some("تسجيل.mp4".into()),
                size,
                1_700_000_000_123,
                |offset, len| {
                    // Platform streams may return short reads.
                    Ok((offset..offset + len.min(4095))
                        .map(|i| (i % 251) as u8)
                        .collect())
                },
            )
            .unwrap();
            assert_eq!(fp.name, "تسجيل.mp4");
            assert_eq!(fp.size, size as i64);
            assert_eq!(fp.last_modified, 1_700_000_000_123);
            assert_eq!(fp.hash, hash, "file size {size}");
        }
    }
}
