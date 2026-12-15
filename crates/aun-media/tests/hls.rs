#![allow(clippy::unwrap_used, clippy::expect_used)]

//! D11 pre-encode: Core's ladder must equal the server's (fixture generated from AlUmmahNow
//! `apps/media/container/ladder.mjs`), and packaged rungs must play.

use std::path::Path;
use std::process::Command;

use aun_media::CancellationToken;
use aun_media::hls::{
    AUDIO_RENDITION, GOP_SECONDS, HlsTracks, PackageOptions, SEGMENT_SECONDS, SINGLE_FILE_MAX_BYTES,
    STREAM_FILE, encode_fps, ladder, package_mp4, package_rendition, renditions_files,
};
use serde_json::Value;

const SERVER: &str = include_str!("fixtures/hls/server_ladder.json");

#[test]
fn ladder_matches_the_server_for_every_fixture_size() {
    let fixture: Value = serde_json::from_str(SERVER).unwrap();
    assert_eq!(fixture["segmentSeconds"], SEGMENT_SECONDS);
    assert_eq!(fixture["gopSeconds"], GOP_SECONDS);
    // AlUmmahNow `STREAM_FILE_MAX_BYTES` / `PREBUILT_LIMITS.maxSingleFileBytes` (40 GiB): a
    // pre-encoded stream.mp4 is one file up to the size the server accepts, not one R2 PUT
    assert_eq!(fixture["streamFileMaxBytes"], SINGLE_FILE_MAX_BYTES);
    const { assert!(SINGLE_FILE_MAX_BYTES > 5 * 1024 * 1024 * 1024) };
    let cases = fixture["cases"].as_array().unwrap();
    assert!(cases.len() >= 30);
    for case in cases {
        let (w, h, r) = (
            case["width"].as_u64().unwrap() as u32,
            case["height"].as_u64().unwrap() as u32,
            case["rotation"].as_i64().unwrap() as i32,
        );
        let ours = ladder(w, h, r).unwrap();
        let theirs = case["ladder"].as_array().unwrap();
        assert_eq!(ours.len(), theirs.len(), "{w}x{h}@{r}");
        for (a, b) in ours.iter().zip(theirs) {
            assert_eq!(a.name, b["name"].as_str().unwrap(), "{w}x{h}@{r}");
            assert_eq!(
                (a.width, a.height),
                (
                    b["width"].as_u64().unwrap() as u32,
                    b["height"].as_u64().unwrap() as u32
                ),
                "{w}x{h}@{r} {}",
                a.name
            );
            assert_eq!(u64::from(a.maxrate), b["maxrate"].as_u64().unwrap());
            assert_eq!(u64::from(a.audio_bitrate), b["audio"].as_u64().unwrap());
            assert_eq!(a.bufsize, a.maxrate * 2);
            assert_eq!(
                a.profile,
                if a.height >= 720 || a.width >= 1280 {
                    "high"
                } else {
                    "main"
                }
            );
        }
    }
    assert!(ladder(0, 0, 0).is_err());
    assert_eq!(encode_fps(59.94), 30.0);
    assert_eq!(encode_fps(25.0), 25.0);
}

fn have_ffmpeg() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn ffmpeg(args: &[&str]) {
    let out = Command::new("ffmpeg")
        .args(["-hide_banner", "-nostdin", "-v", "error", "-y"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "ffmpeg {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// What a platform encoder writes for one rung: progressive MP4, H.264 with a keyframe every 2 s
/// (B-frames on), AAC stereo.
fn encode_rung(dir: &Path, width: u32, height: u32, seconds: u32) -> std::path::PathBuf {
    let out = dir.join(format!("{height}.mp4"));
    let size = format!("{width}x{height}");
    let dur = seconds.to_string();
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        &format!("testsrc2=size={size}:rate=30:duration={dur}"),
        "-f",
        "lavfi",
        "-i",
        &format!("sine=frequency=440:sample_rate=48000:duration={dur}"),
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-pix_fmt",
        "yuv420p",
        "-g",
        "60",
        "-keyint_min",
        "60",
        "-sc_threshold",
        "0",
        "-bf",
        "2",
        "-c:a",
        "aac",
        "-ac",
        "2",
        "-b:a",
        "96k",
        "-movflags",
        "+faststart",
        out.to_str().unwrap(),
    ]);
    out
}

#[test]
fn packaged_rungs_decode_end_to_end_like_the_server_checks() {
    if !have_ffmpeg() {
        eprintln!("skipped: ffmpeg not installed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let rungs = ladder(1280, 720, 0).unwrap();
    for rung in &rungs {
        let mp4 = encode_rung(dir.path(), rung.width, rung.height, 15);
        let pkg = package_mp4(
            &mp4,
            &dir.path().join(&rung.name),
            rung.segment_seconds,
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(pkg.segment_seconds, vec![6.0, 6.0, 3.0], "{}", rung.name);
        // The server decodes every segment through the playlist with -xerror (apps/media/container/server.mjs)
        let playlist = dir.path().join(&rung.name).join("index.m3u8");
        ffmpeg(&["-xerror", "-i", playlist.to_str().unwrap(), "-f", "null", "-"]);
        let probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-print_format",
                "json",
                "-show_streams",
                "-show_format",
                playlist.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        let info: Value = serde_json::from_slice(&probe.stdout).unwrap();
        let streams = info["streams"].as_array().unwrap();
        let video = streams.iter().find(|s| s["codec_type"] == "video").unwrap();
        assert_eq!(video["codec_name"], "h264");
        assert_eq!(
            (
                video["width"].as_u64().unwrap(),
                video["height"].as_u64().unwrap()
            ),
            (u64::from(rung.width), u64::from(rung.height))
        );
        let audio = streams.iter().find(|s| s["codec_type"] == "audio").unwrap();
        assert_eq!(
            (
                audio["codec_name"].as_str().unwrap(),
                audio["channels"].as_u64().unwrap()
            ),
            ("aac", 2)
        );
        let duration: f64 = info["format"]["duration"].as_str().unwrap().parse().unwrap();
        assert!((duration - 15.0).abs() < 0.2, "{} lasts {duration}", rung.name);
    }
    let files = renditions_files(
        dir.path(),
        &rungs.iter().map(|r| r.name.clone()).collect::<Vec<_>>(),
    )
    .unwrap();
    assert_eq!(files.len(), rungs.len() * 5);
}

fn probe_streams(playlist: &Path) -> Vec<Value> {
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_streams",
            "-show_format",
        ])
        .arg(playlist)
        .output()
        .unwrap();
    let info: Value = serde_json::from_slice(&probe.stdout).unwrap();
    info["streams"].as_array().unwrap().clone()
}

/// The server's own layout (AlUmmahNow `ffmpegArgs`, -hls_flags single_file + one shared audio
/// rendition): video-only rungs, each one byte-range stream.mp4, and the audio packaged once. Every
/// rendition must decode end to end and its byte ranges tile the file, as `prebuilt.mjs` checks.
#[test]
fn single_file_rungs_and_one_shared_audio_rendition_decode_like_the_server_checks() {
    if !have_ffmpeg() {
        eprintln!("skipped: ffmpeg not installed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("hls");
    let rungs = ladder(1280, 720, 0).unwrap();
    let mut top = None;
    for rung in &rungs {
        let mp4 = encode_rung(dir.path(), rung.width, rung.height, 15);
        let pkg = package_rendition(
            &mp4,
            &root.join(&rung.name),
            PackageOptions {
                segment_seconds: rung.segment_seconds,
                tracks: HlsTracks::Video,
                single_file: true,
            },
            &CancellationToken::new(),
        )
        .unwrap();
        assert!(pkg.single_file);
        assert_eq!(
            pkg.files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(),
            ["index.m3u8", STREAM_FILE]
        );
        top = Some(mp4);
    }
    // The audio once, from one rung's encode
    let audio = package_rendition(
        &top.unwrap(),
        &root.join(AUDIO_RENDITION),
        PackageOptions {
            segment_seconds: SEGMENT_SECONDS,
            tracks: HlsTracks::Audio,
            single_file: true,
        },
        &CancellationToken::new(),
    )
    .unwrap();
    assert!(audio.single_file);
    for name in rungs.iter().map(|r| r.name.as_str()).chain([AUDIO_RENDITION]) {
        let playlist = root.join(name).join("index.m3u8");
        ffmpeg(&["-xerror", "-i", playlist.to_str().unwrap(), "-f", "null", "-"]);
        let text = std::fs::read_to_string(&playlist).unwrap();
        let size = std::fs::metadata(root.join(name).join(STREAM_FILE))
            .unwrap()
            .len();
        // init at 0, segments back to back, ending at the file's last byte
        let mut at = 0u64;
        for range in text.lines().filter_map(|l| {
            l.strip_prefix("#EXT-X-BYTERANGE:").or_else(|| {
                l.strip_prefix("#EXT-X-MAP:URI=\"stream.mp4\",BYTERANGE=\"")
                    .map(|r| r.trim_end_matches('"'))
            })
        }) {
            let (len, off) = range.split_once('@').unwrap();
            assert_eq!(off.parse::<u64>().unwrap(), at, "{name}");
            at += len.parse::<u64>().unwrap();
        }
        assert_eq!(at, size, "{name}");
        let streams = probe_streams(&playlist);
        let kinds: Vec<&str> = streams
            .iter()
            .map(|s| s["codec_type"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            [if name == AUDIO_RENDITION { "audio" } else { "video" }],
            "{name}"
        );
    }
    let names: Vec<String> = rungs
        .iter()
        .map(|r| r.name.clone())
        .chain([AUDIO_RENDITION.to_owned()])
        .collect();
    let files = renditions_files(&root, &names).unwrap();
    assert_eq!(files.len(), names.len() * 2, "two objects per rendition");
}

/// A pre-encoded rung over 4 GiB stays one `stream.mp4` (the server takes up to 40 GiB) and its
/// byte ranges past 4 GiB are right: they tile the file, each starts at a `moof`, and the last
/// segment decodes with the init. Needs a progressive H.264 MP4 big enough, so it is opt-in:
/// `AUN_HLS_BIG_MP4=/path/to/big.mp4 cargo test -p aun-media --test hls -- --ignored over_4_gib`
#[test]
#[ignore = "needs an MP4 over 4 GiB in AUN_HLS_BIG_MP4"]
fn a_single_file_rendition_over_4_gib_has_64_bit_byte_ranges() {
    use std::io::{Read, Seek, SeekFrom};
    const FOUR_GIB: u64 = 4 * 1024 * 1024 * 1024;
    let input = std::path::PathBuf::from(std::env::var("AUN_HLS_BIG_MP4").unwrap());
    // Next to the input: the rendition is as big as it
    let dir = tempfile::tempdir_in(input.parent().unwrap()).unwrap();
    let out = dir.path().join("1080p");
    let pkg = package_rendition(
        &input,
        &out,
        PackageOptions {
            segment_seconds: SEGMENT_SECONDS,
            tracks: HlsTracks::Video,
            single_file: true,
        },
        &CancellationToken::new(),
    )
    .unwrap();
    assert!(pkg.single_file, "one stream.mp4 above 4 GiB");
    let stream = out.join(STREAM_FILE);
    let size = std::fs::metadata(&stream).unwrap().len();
    assert!(size > FOUR_GIB && size <= SINGLE_FILE_MAX_BYTES, "{size}");

    let text = std::fs::read_to_string(out.join("index.m3u8")).unwrap();
    let ranges: Vec<(u64, u64)> = text
        .lines()
        .filter_map(|l| {
            l.strip_prefix("#EXT-X-BYTERANGE:").or_else(|| {
                l.strip_prefix("#EXT-X-MAP:URI=\"stream.mp4\",BYTERANGE=\"")
                    .map(|r| r.trim_end_matches('"'))
            })
        })
        .map(|r| {
            let (len, off) = r.split_once('@').unwrap();
            (len.parse().unwrap(), off.parse().unwrap())
        })
        .collect();
    let mut at = 0u64;
    for &(len, off) in &ranges {
        assert_eq!(off, at);
        at += len;
    }
    assert_eq!(at, size, "the ranges tile the file to its last byte");
    let past: Vec<&(u64, u64)> = ranges.iter().filter(|(_, off)| *off > FOUR_GIB).collect();
    assert!(!past.is_empty(), "segments start past 4 GiB");

    let mut file = std::fs::File::open(&stream).unwrap();
    let mut head = [0u8; 8];
    for &&(_, off) in &past {
        file.seek(SeekFrom::Start(off)).unwrap();
        file.read_exact(&mut head).unwrap();
        assert_eq!(&head[4..8], b"moof", "a segment at {off}");
    }
    // The init and the last segment, read by their ranges, decode
    let (init_len, _) = ranges[0];
    let &(last_len, last_off) = ranges.last().unwrap();
    let mut piece = vec![0u8; init_len as usize];
    file.seek(SeekFrom::Start(0)).unwrap();
    file.read_exact(&mut piece).unwrap();
    let mut tail = vec![0u8; last_len as usize];
    file.seek(SeekFrom::Start(last_off)).unwrap();
    file.read_exact(&mut tail).unwrap();
    piece.extend(tail);
    let last = dir.path().join("last.mp4");
    std::fs::write(&last, piece).unwrap();
    ffmpeg(&["-xerror", "-i", last.to_str().unwrap(), "-f", "null", "-"]);
    eprintln!(
        "stream.mp4 {size} bytes, {} segments, {} past 4 GiB, last at {last_off}",
        ranges.len() - 1,
        past.len()
    );
}
