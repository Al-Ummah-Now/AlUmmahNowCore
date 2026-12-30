# Changelog

All notable changes to `aun-core` are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/). While the version is `0.x`, a minor bump may break the
FFI; such changes are listed under **Breaking**.

## [Unreleased]

## [0.4.0-rc.33] - 2026-12-30

### Fixed

- The newest sign-in stays when an older refresh finishes late. Before, a refresh that was still under way when the
  same account signed in again could put the earlier session back or ask for another sign-in.
- Choosing an account or a channel while its session is refreshed keeps both the choice and the refreshed session.
- The time an upload still takes is right after a slow start. A wait in the first small pieces counted as the line's
  speed, so the app could show several times the real time and still twice as much half-way. It now says a time after
  the third piece, and a wait early on is soon made up for.
- Time without a connection does not count for it either: after a break of up to two minutes the app showed too much.

### Changed

- A step-up sign-in no longer waits for a refresh that is under way.

## [0.4.0-rc.32] - 2026-12-29

### Fixed

- A video that another upload finished meanwhile ends as `Done`. Before, the server refused the next piece (409), its
  offset stayed at an old place, the same piece was sent again a few times and the upload failed. A 409 that names no
  offset is now followed by asking `upload/resume`: when that says the video is finished, nothing more is sent. It is
  completed only when our own bytes finished it, so the size of another file is not saved over the right one. The same
  holds for an upload that is gone (404 or 410).
- `409 job_in_progress` (the server is still busy with the video) is waited for. It counted as a refusal, and an upload
  could fail with all its bytes on the server.

## [0.4.0-rc.31] - 2026-12-29

### Fixed

- A file uploaded again into a video never goes on in the earlier upload of another file. Before, the same size was
  enough, and the video could end up as a mix of both files. An upload still goes on in the one it created itself.
  Another one of the video is used only when it is known to be of the same file: by its content (the server's hash of
  the first and last MiB, or the hash this device kept), else by size and file name. Any other file starts from 0 in
  the same video. With a server that sends no hash and no name, what this device and the app know decides.
- `choose_file` with `compute_checksum` off compared the size only once bytes were sent. It compares the content of
  the first and last MiB too.

### Added

- Every upload tells the server the hash of its first and last MiB (`filehash` in `Upload-Metadata`), and the answers'
  `tusUploadFileName` and `tusUploadFileHash` are read. Another device can then go on with the same file.
- `UploadRequest.file_name` (default `None`): the name of the picked file, for apps that upload a copy with another
  name. The server gets this name, in the fingerprint and with the upload.
- `UploadRequest.reupload_file_name` (default `None`): the original file name the server kept for the video of
  `reupload_video_id`, used when the server names none with the earlier upload.

### Changed

- Rust `aun_upload::UploadRequest` struct literals now require both fields.

## [0.4.0-rc.30] - 2026-12-29

### Fixed

- After the last byte of a file the server hands the whole file over and answers only then, sometimes after more
  than a minute. On a good line (measured above 3 Mbit/s, until it falls below 2 Mbit/s):
  - That wait may last 180 s. Before, after 45 s it was taken for a dead connection and the last piece was sent
    again.
  - The time of the last piece is not measured. Before, the line looked slow after it, and the next upload began
    with small pieces.
  On a slow line, and on one that was not measured yet, nothing changes.

## [0.4.0-rc.29] - 2026-12-28

### Fixed

- On a line that breaks, little is sent twice, also when the server keeps nothing of a piece whose connection
  broke. A piece takes at most 10 s (before: about 25 s) and at most a twelfth of the time the line usually
  stays up, from 64 KiB (before: 256 KiB). On a line that became steady the pieces grow again within minutes.
- How long the line stays up is kept for each account and server. An upload that goes on after an app start, or on
  another network, does not learn it again by losing pieces.
- The next upload engine of an account opens right after `shutdown()` of the last one, also while the answer to a
  request is still out. Before, it failed with `Conflict` ("is the app already running?") until then, for example
  when another account was chosen and the first one again. Both work on the same queue meanwhile: what the late
  answer says is kept, and no upload runs twice.

### Added

- `UploadEngine.stopped()`: returns once no request of the engine is out any more. An app that took the `Conflict` for
  that sign calls it after `shutdown()` instead.
- The server names the smallest piece it wants: `minChunkSize`, optional, in the upload session.

## [0.4.0-rc.28] - 2026-12-28

### Fixed

- Uploads work on slow and broken lines:
  - A piece may take as long as the line needs. The limit for a whole request (30 s unless the app set
    another) also ended pieces that were moving, so a 64 MiB piece failed on every line below about
    18 Mbit/s, each time from its first byte.
  - Trouble with the line or the server (no connection, a timeout, 408, 423, 429, 5xx) never ends an
    upload. It waits, longer each time up to 5 minutes, and goes on from the offset the server names.
    Before, 8 breaks in the whole upload ended it: bytes that arrived did not set the count back.
  - A connection on which nothing moves is noticed and replaced. Before, an HTTP/2 connection that was
    dead but not closed took every new try.
  - The number of bytes sent counts what the server has, so it no longer jumps back after a break.
  - Lost answers do no harm: the server is asked for the upload it may have made before another is
    created, and an upload whose last answer got lost ends as done, not as failed.
  - A token that ends more than once during an upload is renewed each time. Signed out, the upload waits
    for the sign-in.
  - A server that lost some bytes names a lower offset, and the upload goes on from there: the same upload,
    no error, however often it happens. After a 404 or 410 for an upload the server still names, it is asked
    once more before a new one starts.
  - A 409 that asking for the offset does not explain is tried a few times with waits, not without end.

### Changed

- Pieces take about 25 s to send, from 256 KiB up to the server's recommendation, by measured speed.
- On a slow line (below 2 Mbit/s), and until the line was measured, one upload runs at a time.
- An upload that waits after an error is `Waiting`, no longer `Queued`.
- `UploadConfig.max_attempts` (Rust) counts only refusals that waiting does not explain.

### Added

- `UploadInfo.waiting_for` (`Internet`, `Wifi`, `SignIn`, `Server`), `retry_at_ms`, `slow` and `seconds_left`.
  `slow` is for showing: it comes after about a minute of slow sending and goes after a minute on a good line.
- `UploadEngine.choose_file(id, file_path)`: the person chose the file again after it was gone; the same video
  goes on from the saved place. `last_error_code` is `source_missing` or `source_changed` in these cases.
- `UploadInfo.finish_by`: the last day to finish an upload, a date without a time zone, from the server's
  `finishBy`. Asked again every hour, also while an upload rests. Not set: nothing will be removed.
- `UploadEngine.network_changed()`: call it when the device moved to another network.
- Uploads saved by earlier versions go on where they were.

## [0.4.0-rc.27] - 2026-12-27

### Fixed

- The notification list reads the server's rows. It expected numbers for the time and a `readAt` field, and failed
  as soon as there was one notification.
- One row the client cannot read no longer fails a whole list of playlists, events, notifications, duplicate
  groups or playlist suggestions: it is left out and logged. A list of several rows with none readable is still an
  error. A playlist without a `channelId` reads as a personal one.

## [0.4.0-rc.26] - 2026-12-27

### Fixed

- A pause or cancel at the wrong moment no longer gets lost (#107). The upload engine could overwrite
  it with its own next state: mostly during the request that opens the upload session, and just as an
  upload began. A paused upload then showed Hashing, Initiating or Uploading with nothing running
  until the app restarted, or went on by itself when the network came back; a cancelled one could
  upload after all. Resuming right after a pause could get stuck the same way. The engine now changes
  the state only while the upload is neither stopped nor finished.
- Pausing an upload that already finished or failed no longer tells listeners it is paused.

## [0.4.0-rc.25] - 2026-12-22

### Fixed

- Uploads start again by themselves when the video host loses them (#105). The host sometimes
  answers 201 to a new TUS upload and then 404 to its first PATCH; two in a row ended the upload as
  FAILED. While the server has accepted no byte, the engine now starts a new upload up to 4 times,
  at once and then after 1, 3 and 8 seconds. Pause, cancel, going offline and Wi-Fi-only stop the
  wait. Once bytes were accepted it still recovers once per run, and a deleted video or one of
  another account still fails at once.

### Changed

- The doc comments of what Core exports name no brand: the deprecated `default`-only constructors
  say "the tenant `default`", and examples use `example.org` and `MyApp`. They are kept in the
  shipped library and in the Swift, Kotlin and C# bindings, so another brand's app no longer
  carries "Al Ummah Now" in them. A test and a check on the Linux library keep it so.

## [0.4.0-rc.24] - 2026-12-20

### Fixed

- Linux (x64 and arm64): `libaun_core.so` in 0.4.0-rc.23 could not be loaded ("undefined symbol:
  set_rows_f32_i32_rte_data"), so every call into Core from the NuGet package failed on Linux. A newer
  glslc on the build runner (conda-forge shaderc 2026.5, glslang 16.7) failed 16 of whisper.cpp's
  Vulkan shaders, which whisper.cpp leaves out without failing the build. The Linux build now pins
  the glslc and Vulkan headers that built 0.4.0-rc.22, rebuilds whisper.cpp when they change, and
  fails if the library is missing any shader. Windows, macOS, iOS and Android were not affected.
- Skip 0.4.0-rc.23: its Linux libraries are broken. Use 0.4.0-rc.24, which has the same API.

## [0.4.0-rc.23] - 2026-12-20

Do not use on Linux: its `libaun_core.so` cannot be loaded. Use 0.4.0-rc.24.

### Added

- Tenants: more than one brand on one platform (wiki AUN-TENANTS §3.5), in Rust, Swift, Kotlin and C#.
  The app passes the brand's ID and hosts; Core holds no brand. Al Ummah Now is the tenant `default`
  and keeps every path, key and stored record as it was.
  - `Tenant` (from `TenantConfig`): `auth_url`, `api_url`, `admin_api_url`, `web_url`, `owns_url`,
    `path`, `storage_key`, `check_token`, `short_link`, `parse_short_link`.
  - Constructors that take a tenant: `AuthManager.for_tenant`, `auth_manager_discover_for_tenant`,
    `ApiClient.for_tenant`, `OfflineQueue.open_for_tenant`, `OfflineSyncEngine.open_for_tenant`,
    `OfflineDownloadStore.open_for_tenant`, `UploadEngine.open_for_tenant`,
    `TelemetryClient.for_tenant` and `AgentActivityLog.open_for_tenant`. Pass the paths the app has
    always used: another tenant's data goes to `aun-tenants/<id>/` next to them.
  - `AuthManager.tenant_id` and `ApiClient.tenant_id`.
  - Refused with `Unauthorized`, code `wrong_tenant`: a token of another tenant (at sign-in, on
    refresh and before any request), a stored session of another tenant (it reads as signed out), a
    host that is not the tenant's, and a queue, offline store or upload engine given another tenant's
    client. A tenant other than `default` needs the `tenant_id` claim in its tokens.

### Changed

- The constructors from before tenants existed, and `ApiClient.new`, refuse a token that names
  another tenant than `default`. Today's tokens name none, so nothing changes for the apps.

### Deprecated

- `AuthManager.new`, `auth_manager_discover`, `ApiClient.new`, `OfflineQueue.open`,
  `OfflineSyncEngine.open`, `OfflineDownloadStore.open`, `UploadEngine.new`,
  `UploadEngine.with_source_opener`, `TelemetryClient.new`, `AgentActivityLog.open`,
  `short_link_origin_for`, `short_link_for` and `share_short_link`. They keep working, for Al Ummah
  Now only. UniFFI has no deprecation attribute, so the bindings say it in the documentation.

## [0.4.0-rc.22] - 2026-12-16

### Fixed

- en: Core 0.4.0-rc.22 preserves Android native debug symbols so Play Console can show Rust function names and source lines in crash reports.
- ar: يحتفظ الإصدار ٠.٤.٠-rc.٢٢ من النواة برموز التصحيح الأصلية لنظام أندرويد، ليتمكّن Play Console من عرض أسماء دوال Rust وأرقام أسطر الشيفرة في تقارير الأعطال.

## [0.4.0-rc.21] - 2026-12-15

### Changed

- `aun_media::hls::package_rendition` keeps a single-file rendition as one `stream.mp4` up to
  `SINGLE_FILE_MAX_BYTES` = 40 GiB (was 4 GiB), the server's new pre-encoded limit (AlUmmahNow
  #2554, `STREAM_FILE_MAX_BYTES`, `PREBUILT_LIMITS.maxSingleFileBytes`). The apps upload a rendition
  file to staging in 32 MiB `?part=n` PUTs and the server publishes it to R2 with a multipart
  upload, so no one-PUT (5 GiB) limit applies any more. Long pre-encoded videos now store two
  objects per rung instead of falling back to `init.mp4` + one object per 6 s segment above 4 GiB.
  `hls_single_file_max_bytes()` returns the new value; no FFI signature changes. Needs AlUmmahNow
  #2554 in production before apps ship it: an older server refuses a `stream.mp4` over 4 GiB.
- Tests: the server-ladder fixture carries `streamFileMaxBytes` and must equal the constant; an
  opt-in test (`AUN_HLS_BIG_MP4`, `--ignored over_4_gib`) packages a real MP4 over 4 GiB and checks
  the byte ranges past 4 GiB tile the file, start at a `moof` and decode.

## [0.4.0-rc.20] - 2026-12-15

### Added

- Suggested playlists and suggested videos for Studio (AlUmmahNow wiki AUN-PLAYLIST-SUGGEST),
  in Rust, Swift, Kotlin and C#. The functions cover every route of the API:
  - `playlist_suggestions`, `playlist_suggestion`, `playlist_suggestion_dismiss`,
    `playlist_suggestion_restore` and `playlist_suggestion_accept`
  - `playlist_suggest_scan`, `playlist_suggest_job` and `playlist_suggest_poll_job` (from 2 s with
    backoff and jitter, at most 30 s)
  - `suggested_videos` (the picker's Suggested row: the last 50 seed ids are sent)
  - `playlist_suggestions_enabled` (the `playlistSuggestions` switch)
  - `new_playlist_suggest_action_key` and `playlist_suggest_job_is_active`

  Unknown future kinds, reasons, visibilities and job statuses decode as `Unknown`. These routes
  send the app's language, so errors come back localized like the duplicates routes.
- `playlist_create_with_videos(channel_id, metadata, video_ids)`: creates a playlist holding the
  videos in that order (at most 1,000). A suggestion is created this way and then accepted.

## [0.4.0-rc.19] - 2026-12-12

### Added

- Typed Studio and viewer duplicate-management clients, including entitlement lookup, video
  resolution, job polling and localized API errors in Rust, Swift, Kotlin and C#.
- Browser-compatible upload claim fingerprints on queued uploads and explicit batch initiate.

### Breaking

- Exhaustive error handlers must account for the new localized API error variant.

## [0.4.0-rc.18] - 2026-12-09

### Added

- D11 pre-encode in the server's own HLS layout, so a pre-encoded upload is stored like a server
  encode (AlUmmahNow `f877e2aa6`): two objects per rendition instead of one per 6 s segment, and the
  audio once instead of in every rung.
  - `aun_media::hls::package_rendition` with `PackageOptions { segment_seconds, tracks, single_file }`:
    `HlsTracks::Video` packages a rung's video alone, `HlsTracks::Audio` the audio alone (cut at the
    first audio frame past each 6 s; a tail under half a second joins the last segment),
    `HlsTracks::Both` both (the older layout). With `single_file`
    the rendition is `index.m3u8` + one `stream.mp4`: the init at byte 0, then every segment, addressed
    by `EXT-X-BYTERANGE`, tiling the file to its last byte. A file that would pass
    `SINGLE_FILE_MAX_BYTES` (4 GiB, one R2 PUT) falls back to `init.mp4` + segment files;
    `HlsPackage.single_file` says which was written. Rendition files left in the folder by an earlier
    run are removed first, and everything written is removed again on an error or a cancel.
  - Constants `STREAM_FILE`, `SINGLE_FILE_MAX_BYTES`, `AUDIO_RENDITION` (`audio`) and
    `SHARED_AUDIO_BITRATE` (128 000), mirroring `apps/media/container/ladder.mjs`.
  - FFI: `hls_package_rendition(input_mp4, out_dir, segment_seconds, tracks, single_file, cancel)`
    returning `HlsRendition`, the `HlsTracks` enum, `hls_audio_rendition`, `hls_shared_audio_bitrate`
    and `hls_single_file_max_bytes`. `renditions_files` lists the `audio` folder like a rung.
  - Upload: declare the rungs plus `audio`; a `stream.mp4` above the staging answer's `maxFileBytes`
    goes up in parts of `partBytes` (`PUT …/files/<rung>/stream.mp4?part=1` …).

### Unchanged

- `hls_package_mp4` / `package_mp4` keep writing `init.mp4` + `seg_00001.m4s`… with the audio muxed
  into every rung; the server keeps taking that layout.

## [0.4.0-rc.17] - 2026-12-08

### Added

- New crate `aun-agent-local` (AUN-AGENTS-LOCAL, agents driving desktop Studio on the same computer):
  - `schema/tools.json`: the canonical `studio_*` tool list (25 tools from spec §5), with English and
    Arabic titles and descriptions, JSON Schema 2020-12 `inputSchema`s, `readOnly` / `destructive` /
    `requiresConfirmation` flags, whether the tool calls the server, and a `capability` tag so each OS
    build lists only what it supports.
  - MCP JSON-RPC 2.0 with the stdio framing (one message per line, 4 MiB cap, no batches), `initialize`
    version negotiation (`2026-07-28`, `2025-11-25`), `tools/call` parsing, the `input_required`
    confirmation envelope and the untrusted-data envelope.
  - `MediaHandleStore`: allowed folders and opaque session handles (`m_<32 hex>`); paths are
    canonicalised, `..` (`path_traversal`) and symlinks out of an allowed folder (`symlink_escape`) are
    refused. `OutputFolder` writes only plain file names in Studio's folder and never over a file Studio
    didn't create. Caption files ≤ 1 MB (`captions_too_large`), thumbnails ≥ 320×180 and ≤ 2 MB.
  - `ActivityLog`: the local 30-day activity list (JSON Lines, store lock, pruned on open and on record).
- `aun_common::agent_marker`: `sanitize_agent_name` (controls, CR/LF, invisible and bidi characters
  removed, whitespace collapsed, ≤ 64 characters, Arabic kept) and the `X-AUN-Agent` wire value (non-ASCII
  percent-encoded as UTF-8).
- `aun-api`: `RequestSpec.agent_name` / `RequestSpec::with_agent` sends `X-AUN-Agent` per call, next to
  `X-AUN-Client`; a name with nothing printable left fails with `invalid_agent_name` instead of dropping
  the marker. Offline-queued writes keep their marker when replayed.
- FFI: `ApiCall.agent_name` and `PathCall.agent_name` (default `None`); `agent_tools_catalog_json`,
  `agent_tools_list_json`, `agent_check_tool_call`, `sanitize_agent_name`, `agent_validate_thumbnail`,
  `agent_is_valid_output_name`, `agent_max_caption_file_bytes`, the `agent_rpc_*` frame helpers,
  `agent_initialize_result_json`, `agent_parse_tool_call`, `agent_tool_result_json`,
  `agent_tool_error_json`, `agent_input_required_json`, `agent_untrusted_json`, and the
  `AgentMediaHandles`, `AgentOutputFolder`, `AgentFrameDecoder` and `AgentActivityLog` objects.

### Changed

- `X-AUN-Agent` is now a client-managed header: passing it in `headers` is refused, use `agent_name`.

## [0.4.0-rc.16] - 2026-12-07

### Added

- `UploadRequest.reupload_video_id` (default `None`): upload a file again into an existing video (a failed
  one, or one that needs uploading again) instead of creating a duplicate. The upload never calls
  `upload/initiate`: its first session comes from `upload/resume/{id}`, which continues the earlier upload
  when it is the same size and starts a new one otherwise. A video that already finished (409, code
  `completed`), one only its import can send again (409 `import_reupload`) or one that is gone (404) fails
  the upload at once instead of retrying. The field is kept in the upload manifest, so a restart goes on
  into the same video.
- An upload whose earlier TUS upload is gone (404/410) and whose `upload/resume` names that same upload
  again (its bytes were lost, e.g. a video flagged `needs_reupload`) starts a new TUS upload in the same
  video instead of failing with `not_found`. `upload/resume` answering 409 `completed` or `import_reupload`
  fails any upload at once instead of retrying.

### Changed

- `aun-media`: dropped `480p` from the HLS pre-encode ladder to match the server's 3-rung ladder (`360p`, `720p`, `1080p`).

### Breaking

- Rust `aun_upload::UploadRequest` struct literals now require a `reupload_video_id: Option<String>` field.
  Persisted manifests without it load as `None`; the FFI record defaults it, so Swift, Kotlin and C# callers
  are unchanged.

## [0.4.0-rc.15] - 2026-12-07

### Added

- `UploadRequest.is_draft` (default `false`): an upload can be saved as a draft, sent as initiate's `isDraft`
  (the server keeps a draft private). It is kept in the upload manifest, so a resumed upload stays a draft.

### Breaking

- Rust `aun_upload::UploadRequest` struct literals now require an `is_draft: bool` field. Persisted
  manifests without it load as `false`; the FFI record defaults it, so Swift, Kotlin and C# callers are unchanged.

## [0.4.0-rc.14] - 2026-11-28

### Fixed

- Telemetry scrubbing replaces account names in local file paths (`/Users/…`, `/home/…`, `C:\Users\…`, `file:///…`) with `[user]`, and UNC hosts and shares with `[host]`/`[share]`.
- Hardened URL construction, redirect handling, OAuth discovery/callback validation, TUS upload metadata/resume paths, WebVTT caption escaping, model download security, and update artifact URL checks against injection and cross-origin token leakage (see `docs/security/injection-audit.md`).

## [0.4.0-rc.13] - 2026-11-27

### Added

- `aun-telemetry` FFI (`TelemetryClient`, `ConsentState`, `CrashReport`, `Breadcrumb`, `BreadcrumbLevel`, `EventKind`, `TelemetryConfig`, `AppInfo`, `FlushReport`, `HttpSink`) exposed across Swift, Kotlin, and C# via UniFFI (`AlUmmahNowCore#76`). Opt-in by default (`ConsentState::Undecided`), offline disk persistence with atomic revocation/purge, crash-safe flush gating, and automatic PII scrubbing.

## [0.4.0-rc.12] - 2026-11-26

### Added

- Resumable uploads from platform streams, such as Android content URIs, without a staging copy.

### Breaking

- Rust `UploadManifest` struct literals now require a `source: UploadSourceKind` field.
  Existing persisted manifests default to `UploadSourceKind::Path`.

## [0.4.0-rc.11] - 2026-11-26

### Added

- Bilingual playlist display text and localized playlist fields in native search.

### Breaking

- Rust `SearchSuggestion` struct literals now take optional `title_localized` and
  `description_localized` fields.
  The Kotlin constructor adds two trailing nullable parameters that default to `null`.
  Recompile Kotlin binaries against the updated bindings.

## [0.4.0-rc.10] - 2026-11-26

### Added

- Public, unlisted, and private visibility for video uploads and edits, including bulk edits.
- Native playlist operations for personal and channel playlists, including the personal `mine`
  filter, visibility, and adding or removing videos.

### Changed

- Refreshed the pinned api-videos OpenAPI contract from v1.0.0 to v1.4.0, covering 261 paths
  (up from 132) and 344 generated Rust operations (up from 191).

### Breaking

- Rust `aun_upload::UploadRequest` struct literals now take `visibility`. Set it to `None` to
  keep using the legacy `is_public` field. Existing saved uploads and native constructors still
  accept an omitted visibility.
- Channel membership now starts with an invitation. Migrate `post_channel_member_add` and the
  `post_ChannelMemberAdd` operation ID to `post_channel_invite_create` / `post_ChannelInviteCreate`.
  The invitation takes `handle` or `email` with `role` and returns both members and invitations.
- `get_profile_current_fetch` now takes `GetProfileCurrentFetchParams` with optional `lang`.
  Pass `&Default::default()` to omit it.
- Comment dislikes now return HTTP 410 with code `dislikes_disabled`. The generated
  `post_comment_dislike_create` has no typed success response and returns `Result<serde_json::Value>`.
- `DeleteVideoDeleteResponse` drops `series`.
- The following generated Rust fields now use `Option`.
  - `header_channel_id` in playlist create, update, delete, add-video and remove-video params,
    comment create, update and delete params, and subscription create and delete params.
  - `channel_id` on comment records and their authors in comment list, replies and create responses.
  - `GetSearchSuggestionsGetParams.q`, `GetTrendingVideosSectionResponseDataItem.trending_metadata`,
    `PostPlaylistCreateBody.title`, `PostVideoBulkUpdateBody.video_ids` and `changes`, and
    `PutNotificationSettingsUpdateBody.settings`.
- Generated struct literals must account for added fields, such as watch-history `q`,
  search-suggestion `offset`, and channel member `invites`.
  Use `..Default::default()` in literals that can use defaults for newly added fields.

## [0.4.0-rc.9] - 2026-11-26

### Added

- `LoginPrompt::StepUp { max_age_seconds }` in Rust and UniFFI sends `prompt=login` and `max_age`.
  Completion requires a fresh `auth_time` before saving tokens and allows up to 60 seconds of
  future clock skew. When an account is already active, the callback must be for that account.
- `search_suggestions_page(query, cursor)` over UniFFI (`fetch_suggestions_page` in Rust) loads scoped
  results when a picker opens with blank text. Pass `next_cursor` back with the same query and scope
  while `has_more` is true. Typed queries use one page. The list-returning API still skips blank text.

### Fixed

- Raw API requests return HTTP 304 successfully and expose response headers. Translation sync saves
  the bundle's ETag and sends it back as `If-None-Match`. Metadata checksums still determine when
  a bundle needs revalidation. Existing on-disk caches load without an ETag.

### Breaking

- Rust `RawResponse`, `RemoteBundle` and `CachedBundle` struct literals must specify the new
  `headers` or `etag` field. UniFFI `ApiResponse` constructors now take `headers`.
- Custom implementations of the generated `ApiClient` interface need to implement the new
  `search_suggestions_page` method.
- `LoginPrompt` adds a payload-bearing `StepUp` case. Update exhaustive matches and regenerate
  native bindings. C# uses a record hierarchy, so use `new LoginPrompt.Login()` or
  `new LoginPrompt.Default()` for the existing cases.

## [0.4.0-rc.8] - 2026-11-26

### Added

- `AuthManager.token_for_account(user_id, force_refresh)` is available through UniFFI for clients
  that need a token for a specific signed-in account.

### Fixed

- Matching channel and playlist auto-download rules share their newest eligible episodes.
  Files from a removed rule stay while another rule still needs them and free storage when
  they roll out of every active rule's window.
- Uploads keep the server's failure code across restarts and clear failure metadata when retried.

### Breaking

- `Unauthorized`, `Forbidden`, `NotFound`, `Conflict` and `InvalidInput` errors now carry an
  optional server `code` in Rust and UniFFI. Update native patterns and constructors that bind
  the associated fields.
- `UploadInfo` adds optional `lastErrorKind` and `lastErrorCode` fields.

## [0.4.0-rc.7] - 2026-11-24

### Breaking

- `aun-api`: the profile and channel `email` is optional (`Option<String>`), as in the api-videos contract:
  the API takes a profile's email from the signed-in account, and channels no longer return one.
- `aun-updates`: `decide` takes `has_root_key` (Rust only; the FFI is unchanged).

### Changed

- App updates (`AUN-APP-UPDATES`): the root-key gate. A build without root keys gets `action: notice` with no URL,
  manifest or tag instead of `install` and `download`, verifies no manifest and allows no download URL. A build with
  root keys takes a `notice` answer as nothing. Below the minimum, a release that is itself below it forces no one.

## [0.4.0-rc.6] - 2026-11-24

### Added

- Epic 14 (`E14-S7`, `Core#53`):
  - New crate `aun-downloads` for plain progressive R2 `video.mp4` offline downloads (per E14-D1/D2/D5/D8 — no encryption, DRM, quality ladder, audio-only downloads, or license expiry): `(user_id, video_id)`-keyed JSON manifest with exclusive `StoreLock`, fsync + atomic rename with rollback on failed save, relative-only local paths, crash-safe two-phase deletion (`Removed` → `confirm_removed`), revocations feed cursor & purge, corrupt/zero-byte quarantine & per-record salvage with container-safe `reconcile_orphaned_paths`, atomic `try_reserve` with monotonic `reservation_id` tokens, free-space reserve accounting across unfinished downloads, and per-rule (`AutoDownloadSource` channel/playlist) `max_episodes` auto-download selection & eviction (`AutoDownloadPlan`).
  - UniFFI exports in `aun-ffi` (`AunCore.swift`) for `OfflineDownloadStore`, `offline_default_download_settings`, `offline_can_start_download`, `offline_select_auto_downloads`, `PlayerMachine` (`aun-player`), and `OfflineSyncEngine` (`aun-sync` CRDT watch state, history, Continue watching, likes, Watch later, timestamped study notes, change listeners, `flush`, and `sync`).
  - Hardened `aun-sync` `sanitize_thumbnail_url` to strip signed/private thumbnail URLs (`/priv/`, `token=`, `sig=`, `X-Amz-Signature`, `bcdn_token=`, `access_token=`, `jwt=`).

### Breaking

- Epic 14 (`E14-S7`, `Core#53`): removed legacy download-manifest helpers from `aun-sync` (`upsert_download`, `remove_download`, `downloads`, `DownloadRecord`, and `SyncChange::Downloads`); offline downloads now live exclusively in the dedicated `aun-downloads` crate (`DownloadStore` / FFI `OfflineDownloadStore`).

## [0.4.0-rc.5] - 2026-11-23

### Added

- Epic 22 (`E22-S7`, `Core#40`):
  - `aun-common::short_links` & UniFFI `short_link_origin_for`, `short_link_for`, `share_short_link`, and `parse_short_link_path` matching `packages/shared-types/src/short-links.ts` (`/v/`, `/s/`, `/@`, `/c/`, `/p/`, `/l/`, `/e/`, `?list=`, `?index=`, `?t=`, and `?lang=ar`).
  - `aun-api::notifications` & UniFFI `ApiClient` methods for the notification bell (`unseenCount` with `9+` / `٩+` formatting, `POST /api/notifications/seen`, `menuOpen` mode, realtime `notifications_state` reducer per `Core#40`), daily quiet hours & prayer-time quiet windows (`GET` / `PUT /api/notifications/settings`), and native push device registration (`PUT` / `DELETE /api/devices/:installId`).
  - `aun-api::events` & UniFFI `ApiClient` methods for `GET /api/me/features` (`eventCalendar`), `GET /api/events`, and live-stream reminder toggles (`POST` / `DELETE /api/live-streams/:id/reminders`).
- App update checks (wiki AUN-APP-UPDATES, APPUPD-5): new crate `aun-updates` (plain Rust, no I/O) with app versions (3 or 4 numeric parts, semver pre-release precedence), the root-signed update key list (`update-keys.json`: serial must rise, revoked keys and yanked versions remembered for good), signed release manifests (`app-release.json`: any valid signature under a trusted, non-revoked key, then repo, tag, channel, no downgrade, replay floor, yanked), the download host rule (every redirect hop: this repo's GitHub release downloads, `objects.githubusercontent.com`, `release-assets.githubusercontent.com`; HTTPS only), and the decision (nothing, a notice closed per version, a bar that can't be closed, or the forced screen only when the build's source confirms an update).
- FFI `UpdateChecker` (state kept as JSON by the app; `apply_answer`, `verify_manifest`, `allowed_download_url`, `dismiss`, `auto_install`, `offline_prompt_kind`, `mark_checked`), records `UpdatePrompt`, `VerifiedRelease`, `ReleaseArtifact`, enum `UpdatePromptKind`, and `compare_app_versions`.
- `spec/app-updates/`: the version table and a signed vector shared with the server (`@al-ummah/shared-types`).

## [0.4.0-rc.4] - 2026-11-22

### Added

- On-device transcription on the GPU (D10, AlUmmahNow TA-13), with the CPU as the automatic fallback. New features `whisper-metal` (macOS: Metal) and `whisper-vulkan` (Windows, Linux: Vulkan) on `aun-media` and `aun-ffi`; the desktop builds (macOS universal dylib, the XCFramework's macOS slice, Windows x64/ARM64, Linux x64/arm64) now use them. Without a usable GPU, whisper runs on the CPU as before. When the GPU cannot load the model or a transcription on it fails (e.g. too little video memory), the model is loaded on the CPU once and used from then on. Progress never goes back.
- FFI `transcription_device()` → `TranscriptionDevice { gpu, backend, name }` (`backend` is `"Metal"`, `"Vulkan"` or `"CPU"`; `None` in builds without on-device transcription); `aun-media`: `transcribe::inference_device()`, `InferenceDevice`.
- `AUN_VULKAN_LOADER` (environment): unset opens the system's loader (Windows: from System32 only); an absolute path picks another loader; any other value, e.g. `none`, keeps Vulkan builds on the CPU.

### Changed

- Vulkan builds never link the Vulkan loader (`vulkan-1.dll`, `libvulkan.so.1`): `aun_core` opens it at run time (`crates/aun-media/build.rs`, `src/transcribe/vulkan_loader.c`), so the library still loads on computers without a GPU driver. CI checks the built DLL and `.so` for it.
- Building `whisper-vulkan` needs the Vulkan headers and `glslc` (Windows: the LunarG Vulkan SDK with `VULKAN_SDK` set; Linux: `libvulkan-dev` and `glslc`).

### Fixed

- whisper.cpp was compiled for the build machine's own CPU (ggml's default `-march=native`), so a shipped desktop library could crash with an illegal instruction (SIGILL) on a user's older CPU. `.cargo/config.toml` now sets a portable baseline for every build: x86-64 needs AVX2, FMA and F16C (Intel Haswell / AMD Excavator or newer); ARM keeps the compiler's default.

## [0.4.0-rc.3] - 2026-11-19

### Added

- `X-AUN-Client` on every API request (`ApiConfig.client`, FFI `ApiClientConfig.client`, default `aun-core/<version> (<os>)`): which app, version and OS is calling, for the servers' request origin (errors and analytics; no identifier). Apps pass e.g. `aun-ios/1.4.0 (iPadOS 18.1)`; the field defaults to `None`, so existing callers keep compiling.

### Changed

- Arabic always formats with Eastern Arabic numerals (٠–٩): the catalog formats messages, numbers and durations for Arabic locales with `NumeralSystem::ArabicIndic` whatever `numerals` says (owner decision 2026-11-15, AlUmmahNow #1488, #1496). Other languages keep the setting (default 0–9).

## [0.4.0-rc.2] - 2026-11-15

### Added
- EDL titles (E19 19.5 + 19.9, brand-kit titles and lower thirds): `edl_apply_json` takes
  `addTitle` (`trackId`, `title`), `setTitle` (`title`, replaced by id: move, retime, reword,
  restyle) and `removeTitle` (`titleId`), with the same all-or-nothing validation as clip edits.
  `edl_flatten_json` adds `titles` (titles of unmuted title tracks in time order: `titleId`,
  `trackId`, `startMs`, `durationMs`, `text` by locale, `style`); `tracks` is unchanged.

### Added
- `AuthConfig.install_id` (FFI, default `None`) and `OAuthConfig::with_install_id`: the install's stable id is sent as `install_id` on the code exchange. Auth stores it on that install's refresh tokens, so "Sign out this device" in the videos admin ends exactly that install's sign-in (AlUmmahNow#442, AlUmmahNowAuth#363). The Admin apps pass their push-device install id.

## [0.4.0-rc.1] - 2026-11-14

### Added
- Desktop Studio (E19, decisions D10/D11 of 2026-11-14), FFI:
  - EDL editing: `edl_apply_json(project, op)` applies one edit (`split`, `trim`,
    `rippleDeleteClip`, `rippleDeleteRange`, and new `join`, `move`, `append`) atomically;
    `edl_flatten_json(project)` lists clip tracks in timeline order with source paths for the
    platform composition APIs. `aun-media`: `Project::{join_clips, move_clip, append_clip, apply,
    flatten}`, `EditOp`, `NewClip`.
  - On-device transcription (D10): `ModelStore` (list, resumable checksum-verified download,
    path, delete), `transcription_on_device_available()`, `transcribe_on_device_json(...)` with a
    `MediaProgress` callback and `MediaCancel`, and `transcript_to_caption_segments_json` for the
    server's on-device transcript upload (`[{startMs,endMs,text}]`, ≤ two lines per cue).
    Desktop builds (Windows, Linux, macOS dylib and the XCFramework's macOS slice) are built with
    `whisper`; the Swift package links libc++ and Accelerate on macOS.
  - Pre-encoded renditions (D11): `hls_ladder(width, height, rotation)` and `hls_encode_fps`
    mirror the server's ladder (checked against a fixture generated from AlUmmahNow
    `apps/media/container/ladder.mjs`); `hls_package_mp4` remuxes one rung's progressive MP4 into
    fMP4 HLS cut like the server's encode (no re-encoding); `renditions_files` lists the upload.
- `aun-common`/FFI: one display-name rule for every native app (owner rule 2026-11-12, mirrors the
  web `resolveDisplayName`): display name in the locale → plain display name → first + last
  (whichever exists) → a name in another language → `""`. No `@handle` (handles belong to
  channels). Blank values count as missing; never the email. FFI:
  `resolve_display_name(NameFields, locale)` and `resolve_display_name_json(profile_json, locale)`,
  which prefers the API's `resolvedDisplayName` and falls back to the rule.

### Changed
- `aun-auth`: `AccountInfo.display_name` follows the rule over the token claims (`name`, then
  `given_name` + `family_name`; OpenAuth `properties` too). A blank `name` is now `None` instead
  of whitespace; it is never a handle or the email.

## [0.3.0-rc.1] - 2026-11-11

### Security
- `aun-auth`/FFI: sign-out revokes the refresh token (RFC 7009, AlUmmahNow#720). `AuthManager.sign_out`
  removes the account from the device at once and revokes its refresh token in the background;
  the new async `sign_out_and_revoke` waits for the revocation (at most 10 s). A failed or slow
  revocation never fails or undoes sign-out. The endpoint is the discovered `revocation_endpoint`,
  else `{issuer}/token/revoke`; `AuthConfig.revocation_endpoint` (default `None`) overrides it.
  The browser session is not ended: apps that want single sign-out open `{issuer}/logout` themselves.

### Added
- `aun-auth`/FFI: `AuthManager.begin_login_with_redirect(prompt, redirect_uri)` for desktop apps that
  receive the code on a loopback listener with an OS-assigned port (RFC 8252 §7.3). The redirect
  must be `http://127.0.0.1:{port}/…`, `http://[::1]:{port}/…` or `http://localhost:{port}/…` (or
  the registered redirect); the code exchange sends the same redirect, and a callback on another
  port is refused.

### Fixed
- `aun-upload`: resuming after the proxy lost an upload (404/410) follows the server's current
  `upload/resume` contract. It returns a new proxy `tusSessionId` and, when the server still holds
  the earlier upload of the same size, its `tusUploadId`: the engine continues at
  `{tus}/{tusUploadId}` from the server's offset, or creates a new upload with the new session.
  Every request goes through the proxy with the bearer token. The direct-to-storage fallback
  (`tusEndpoint`/`tusHeaders`) is gone from the server, so uploads whose proxy session expired
  failed before this fix. Manifests saved with a `Direct` target switch to the proxy on their
  next 404 or 401.

### Changed
- `aun-api`: OpenAPI snapshot refreshed from QA (132 paths; #25). New operations include
  `get_ChannelAccessList`, `post_VideoBulkUpdate`, `post_PlaylistVideosBulkAdd`/`Remove`,
  `put_PlaylistVideosReorder`, `get_PlaylistUploadAddsStatus`/`post_PlaylistUploadAddsCreate` and
  the playlist job routes; `GetSearchSuggestionsGetParams` gains `types` and `channel_id`. The
  codegen maps the documented `/api/v1/…` routes to the `/api/…` paths clients already call.
- `aun-search`: a test pins the suggestion query parameters to the snapshot.

### Changed
- `aun-sync`/`aun-upload`: an open store is now locked against other processes. `SyncEngine::open`
  takes an exclusive lock on `<store>.lock`, and `UploadEngine::open` one per account in the store
  directory. A second open while the first is alive returns `Conflict` instead of both processes
  overwriting each other's state or resuming the same TUS upload. The upload lock is released when
  the engine is dropped, or after `shutdown()` once its transfers have stopped.
- `aun-upload`: manifests are written through a temp file unique to each write, so concurrent saves
  never share a temp file. A throttled transfer now stops promptly on pause, cancel or shutdown.

### Added
- FFI: `ApiClient.request_path(PathCall)` calls an `/api/` path that is not in the pinned OpenAPI
  document yet (for example the Creator Studio routes: `/api/channels/access`,
  `/api/channels/{id}/content`, `/api/videos/bulk-update`), with the same auth, refresh on 401,
  retries and errors as `request`. `headers` carries extras such as `channelId`
  (`Authorization`, `Cookie`, `Host` and `Content-Length` are refused). The template must start with `/api/`; `{name}` parameters are
  percent-encoded, and dot segments, queries, `//` and `%` in the template are refused.
- `aun-search` (new crate) and FFI: live search autocomplete for the native apps.
  `ApiClient.search_suggestions(SuggestionQuery)` calls `GET /api/search/suggestions` with `q`,
  `limit` (1-20, default 8), `types` and `channelId`, once and without retries (a 429 throws
  `RateLimited` with `retry_after_ms`); unknown suggestion types decode as `Query` and malformed rows
  are skipped. `group_search_suggestions` orders groups as completions, videos, channels, playlists,
  categories. `normalize_search_text`/`normalize_arabic` port the server's Arabic-aware search
  normalisation (tashkeel, alef forms, taa marbuta, yeh/alef maqsura, digits, NFKC, accents);
  `search_highlight_ranges` returns match ranges in UTF-16 units; `search_matches` and
  `recent_searches_add`/`_remove`/`_filter` hold the recent-search rules (apps persist the list).
- `aun-api`: `RequestSpec::max_attempts` caps retries for a single request.
- `aun-auth`/FFI: `LoginPrompt` and `AuthManager.begin_login_with_prompt`. `Silent` sends `prompt=none`
  (re-authorize without UI after `ReauthRequired`; `login_required` comes back as `Unauthorized`), `Login`
  sends `prompt=login` ("Add account"), `SelectAccount` sends `prompt=select_account`. `begin_login` still
  sends no `prompt`.

## [0.2.0] - 2026-11-08

### Added
- `aun-media`: `UploadHandoff` record and builder linking a finished job to `aun-upload`.
- `aun-media`: Whisper model manager (resumable, SHA-256 verified downloads), WebVTT and SRT writers,
  chapter suggestions, and whisper.cpp transcription behind the `whisper` feature.
- `aun-player`: platform-neutral player behaviour model for the Epic 13 native players. It is a
  deterministic state machine (inputs + wall-clock → commands) covering the queue with autoplay,
  seeded shuffle and repeat, resume rules (30 s / 95 %), ABR quality caps per device class, network
  and data saver, rate 0.5–2×, ±10 s skip, A–B loop, repeat-N, bookmarks, the sleep timer and chapter
  navigation. Spec in `docs/PLAYER_BEHAVIOUR.md`; 38 JSON conformance scenarios
  (`crates/aun-player/conformance/`) with a Rust runner, and native wrappers can replay them.
- `aun-media`: container/codec probing, EBU R128 loudness, silence and scene detection, waveform
  peaks, scene-aware thumbnail timestamps.
- `aun-media`: encode presets, validated `JobPlan` DAG, job runner with pause/resume/cancel, software
  reference backend and a backend conformance suite.
- `aun-media`: versioned EDL project format (`schemas/edl/v1.json`), migrations, validation, ripple
  delete/split/trim, and render planning that decides stream copy versus re-encode per segment.
- `aun-media`: bidi-aware text shaping and line breaking for titles and burned-in captions.
- `aun-i18n`: the `I18n` catalog. It switches locales at runtime with `LocaleListener` callbacks,
  resolves keys along the fallback chain (`ar-EG` → `ar` → `en`), formats messages with named
  arguments (`{{name}}`, `{name}`, ICU `plural`/`select`/`number`) and supports i18next plural keys.
  CLDR plural rules cover Arabic (six forms), English, Urdu, Turkish, Indonesian, Malay, French and
  more. Also: Eastern Arabic / Persian digits, number and duration formatting, and bidi helpers
  (direction detection, FSI/PDI isolation of mixed-direction arguments). Bundles sync from
  `/api/i18n/config|metadata|translations/{locale}` into an atomic on-disk cache validated by
  checksums. Built-in bundles cover offline first launch. Bundle schema in `schemas/i18n/`.
- `aun-telemetry`: consent-gated `Telemetry` recorder. With consent `unknown` or `denied` nothing
  is recorded or stored; `crash_only` keeps crash reports and breadcrumbs only; narrowing consent
  purges the memory and disk buffer. It scrubs PII (sensitive keys, e-mails, tokens/JWTs, URL
  queries, opaque secrets, phone numbers), samples by session (never crashes), caps size, keeps an
  atomic persistent buffer, a breadcrumb ring buffer attached to the next crash report, and batched
  flush with retry/drop semantics. `QoeTracker` measures startup time, rebuffer count/duration/ratio,
  bitrate switches and stable playback error codes. Sinks: `HttpSink` (JSON batches to a
  configurable URL), `ApiPerformanceSink` (QoE to `POST /api/analytics/events`), `NoopSink`.
  `HttpSink` refuses non-HTTPS URLs (plain `http` only for loopback).
- `aun-sync`: cross-device watch state, history, notes/bookmarks, Watch later and likes as LWW
  registers with tombstones (commutative, idempotent `join`, property-tested). Also: a Lamport
  floor for local writes, an atomic JSON store with outbox and download records, debounced
  position pushes, continue-watching and history queries, change listeners, and
  `ApiSyncTransport` over `aun-api` (server gaps in `docs/SYNC.md`, #13).
- `aun-api`: client generated from the api-videos OpenAPI (`spec/openapi/api-videos.json`,
  `tools/codegen/openapi_to_rust.py`): typed params/bodies/responses for every operation,
  request builders, retries with jittered backoff (idempotent requests or an `Idempotency-Key`),
  `Retry-After` handling, refresh-once-on-401 via `AuthProvider`, error-body mapping, and a
  persistent FIFO offline write queue with coalescing.
- FFI: `ApiClient` (generic `request(ApiCall)` over every operation id), `api_operations()`,
  `TokenSource` callback interface, `OfflineQueue` with `QueueFlushReport`.
- `aun-auth`: OAuth 2 authorization code + PKCE S256 (state/CSRF and redirect checks),
  discovery (RFC 8414), refresh with rotation and single-flight, RFC 8628 device flow
  (pending/slow_down/denied/expired, cancellable), multi-account store over `SecureStorage`
  (max 10, active account + active channel, re-auth flag), `AuthManager` implementing
  `aun_api::AuthProvider`.
- FFI: `AuthManager` (+ `auth_manager_discover`), `DeviceLogin`, `AuthListener`/`AuthEvent`,
  `AccountInfo`, `AuthManager.api_client()`.
- Security: API clients and OAuth endpoints refuse non-HTTPS URLs (plain `http` only for
  loopback), so tokens and codes are never sent in cleartext (`aun_common::security`).

### Changed

- Release workflow no longer pushes to `main`: the Package.swift release commit is created on top
  of the `vX.Y.Z` tag and only the SwiftPM tag `X.Y.Z` is pushed (`scripts/swiftpm-release-tag.sh`,
  `docs/RELEASING.md`). Swift consumers depend on `from: "X.Y.Z"`.
- `aun-upload`: resumable TUS uploads for api-videos. Persistent per-account queue (survives
  restarts, resumes from the server's offset via HEAD), priority + FIFO, 1–5 parallel uploads,
  shared runtime-adjustable bandwidth cap, Wi-Fi-only/offline waiting, SHA-256 checksums with
  duplicate lookup, pause/resume/retry/cancel (TUS terminate), changed-file detection, rate-limit
  aware (one upload session per file, never re-initiated; `Retry-After` honoured), fallback to
  direct upload via `/upload/resume/{videoId}` when the proxy session expired. Feature `watch`:
  desktop folder watching (settle detection, symlinks outside the folder ignored).
  Every TUS request is checked first: endpoints and upload URLs must be https (http only for
  localhost), and on the proxy, where the bearer token is attached, the upload URL must share the
  endpoint's origin, so a hostile `Location` can't collect the token.
- FFI: `UploadEngine`, `UploadListener`, `UploadRequest`/`UploadConfig`/`UploadInfo`/`UploadState`,
  `upload_config_default()`; `UploadEngine.watch_folder` on macOS/Windows/Linux (throws
  `Unsupported` on mobile/TV).
- FFI for `aun-media`: `media_probe_json`, `media_keyframes`, `media_measure_loudness`,
  `media_gain_to_target_db`, `media_detect_silence`, `media_generate_waveform`,
  `media_select_thumbnail_timestamps`, `transcription_model_catalog`, `transcript_to_webvtt`/`_srt`,
  `edl_schema_version`, `edl_load_project` (migrates to the current schema), `edl_validate`,
  `edl_chapters_json`, `MediaCancel`; config defaults. Long operations run off the caller's thread.

## [0.1.0] - 2026-11-08

### Added
- Cargo workspace: `aun-common`, `aun-api`, `aun-auth`, `aun-sync`, `aun-upload`, `aun-media`,
  `aun-i18n`, `aun-telemetry` and the `aun-ffi` UniFFI facade (library `aun_core`).
- FFI error model `AunError` and platform adapters `SecureStorage` and `Connectivity`.
- `core_version()` and `selftest_*` functions used by the Swift, Kotlin and C# smoke tests.
- CI: fmt, clippy, cargo-deny, tests on Linux/macOS/Windows; cross-builds for iOS, iOS simulator,
  macOS universal, tvOS, Android (3 ABIs), Windows x64/arm64, Linux x64/arm64; generated bindings
  with smoke tests in Swift, Kotlin (JVM) and C#.
- Tag-triggered release: XCFramework + Swift Package, AAR (GitHub Packages Maven), NuGet
  (GitHub Packages).
