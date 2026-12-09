//! HLS for desktop Studio's optional pre-encode (D11): the server's ladder, and packaging of one
//! progressive MP4 per rung into fMP4 HLS laid out like the server's own encode: video-only rungs,
//! each one byte-range `stream.mp4`, and the audio once in the shared `audio` rendition
//! ([`package_rendition`]); or the older `init.mp4`, `seg_00001.m4s`… with the audio in every rung
//! ([`package_mp4`]). The server verifies everything before using it.

mod ladder;
mod package;

pub use ladder::{
    AUDIO_RENDITION, FPS_CAP_ABOVE, GOP_SECONDS, HlsRung, MAX_FPS, SEGMENT_SECONDS, SHARED_AUDIO_BITRATE,
    SINGLE_FILE_MAX_BYTES, STREAM_FILE, display_size, encode_fps, ladder,
};
pub use package::{
    HlsPackage, HlsTracks, PackageOptions, PackagedFile, package_mp4, package_rendition, renditions_files,
};
