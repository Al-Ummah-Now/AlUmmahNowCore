# AlUmmahNowCore

هذا المستودع هو النواة المشتركة المكتوبة بـ Rust لكل تطبيقات الأمة الآن الأصلية: عميل الـ API، تسجيل الدخول، المزامنة، محرك الرفع، ونموذج المشغّل، ومحرّك الوسائط الخاص بالاستوديو. تصل التطبيقات إليها عبر ربطات لـ Swift وKotlin وC#.

Al Ummah Now's shared Rust core (`aun-core`) and Studio media engine (`aun-media`). Every native app, on Apple, Android and desktop platforms, takes its API client, sign-in, sync, uploads, player model and media logic from this one library. It is exposed through UniFFI as Swift, Kotlin and C# bindings. The UI, the platform players and the hardware encoders stay in the app repositories.

- Site: [www.alummahnow.net](https://www.alummahnow.net) · Developer site: [alummahnow.dev](https://alummahnow.dev)
- Plan: [`docs/PLAN.md`](docs/PLAN.md) · Changes: [`CHANGELOG.md`](CHANGELOG.md) · Releasing: [`docs/RELEASING.md`](docs/RELEASING.md)
- Consumers: [AlUmmahNowApple](https://github.com/Al-Ummah-Now/AlUmmahNowApple) (Swift Package), [AlUmmahNowAndroid](https://github.com/Al-Ummah-Now/AlUmmahNowAndroid) (AAR), [AlUmmahNowDesktop](https://github.com/Al-Ummah-Now/AlUmmahNowDesktop) (NuGet)

## What it builds

One Rust workspace of 13 crates builds one `aun_core` FFI library per target and three language bindings.

| Artifact | Targets the release builds | Package |
|---|---|---|
| `AunCoreFFI.xcframework` + generated Swift sources | iOS device, iOS simulator (arm64, x86_64), tvOS device and simulator, macOS universal | Swift Package `AunCore` (module `AunCore`), platforms iOS 15, tvOS 15, macOS 12 |
| `aun-core` AAR (`net.alummahnow:aun-core`) | Android arm64-v8a, armeabi-v7a, x86_64 (`minSdk` 24, JNA) | GitHub Packages Maven, Kotlin package `net.alummahnow.core` |
| `AlUmmahNow.Core` NuGet | win-x64, win-arm64, linux-x64, linux-arm64, osx (universal) under `runtimes/<rid>/native` | GitHub Packages NuGet, namespace `AlUmmahNow.Core`, `net8.0` |

The macOS, Windows and Linux native libraries carry on-device transcription (whisper.cpp): on the GPU through Metal (macOS) or Vulkan (Windows, Linux), with the CPU as the automatic fallback when there is no GPU or loader. The mobile and tvOS slices do not.

## Use it

Releases are on the [releases page](https://github.com/Al-Ummah-Now/AlUmmahNowCore/releases). The latest stable release is `v0.2.0`; the `v0.4.0-rc.N` line is a pre-release line that the apps pin today (`0.4.0-rc.14`). Each release carries the XCFramework, the Swift sources, the AAR, the `.nupkg`, the bindings sources and `SHA256SUMS.txt`.

**Swift (iOS, iPadOS, tvOS, macOS)**

```swift
.package(url: "https://github.com/Al-Ummah-Now/AlUmmahNowCore", from: "0.2.0")
// target dependency: .product(name: "AunCore", package: "AlUmmahNowCore")
import AunCore
print(coreVersion())
```

Depend on a version, never on `main`: the release workflow tags a release-only commit `X.Y.Z` (no `v`) whose `Package.swift` names the release's own XCFramework and checksum. `Package.swift` on `main` points at an older release on purpose (see `docs/RELEASING.md`).

**Kotlin (Android)**, GitHub Packages Maven (a token with `read:packages` is needed even though the repository is public):

```kotlin
repositories {
    maven("https://maven.pkg.github.com/Al-Ummah-Now/AlUmmahNowCore") {
        credentials { username = gprUser; password = gprToken }
    }
}
dependencies { implementation("net.alummahnow:aun-core:0.2.0") }
// import net.alummahnow.core.*
```

**C# (.NET 8+)**, GitHub Packages NuGet:

```sh
dotnet nuget add source https://nuget.pkg.github.com/Al-Ummah-Now/index.json -n aun -u <user> -p <token>
dotnet add package AlUmmahNow.Core --version 0.2.0
```

```csharp
using AlUmmahNow.Core;
Console.WriteLine(AunCoreMethods.CoreVersion());
```

## Crates

| Crate | What it does |
|---|---|
| `aun-common` | Shared error model, platform-adapter traits, display names, short links, clock and ids |
| `aun-api` | Typed api-videos client generated from the pinned OpenAPI snapshot (`spec/openapi/api-videos.json`, "Al Ummah Now API 1.4.0", 261 paths): retries, auth refresh hook, offline write queue, notifications, playlists, visibility |
| `aun-auth` | OAuth 2 + PKCE (S256), device authorization (RFC 8628), several accounts, a `SecureStorage` adapter for tokens |
| `aun-sync` | Watch-state, history, notes and offline-library sync with last-writer-wins registers |
| `aun-upload` | Resumable TUS upload engine for the api-videos TUS proxy: batch queue, persistence, throttling, sources that stream without a staging copy, optional folder watch (`watch` feature) |
| `aun-media` | Studio media engine: probe and loudness analysis, encode job graph, HLS ladder, proxies, thumbnails, waveform, whisper transcription, SRT and WebVTT export, EDL edit projects (`schemas/edl/v1.json`), Arabic text shaping |
| `aun-player` | Platform-neutral player behaviour (queue, resume, quality selection, repeat, sleep timer) with a conformance suite (`docs/PLAYER_BEHAVIOUR.md`) |
| `aun-search` | Search suggestions client, grouping, recent searches, Arabic-aware normalisation and highlight |
| `aun-downloads` | Offline downloads manifest, storage policy and availability sync |
| `aun-agent-local` | Agents driving desktop Studio: `studio_*` tool schemas, local MCP JSON-RPC framing, allowed-folder media handles, the activity list |
| `aun-updates` | App update checks: version precedence (`spec/app-updates`), signed release manifests, update key lists, the notice decision |
| `aun-telemetry` | Consent-gated analytics, QoE events, crash breadcrumbs, PII scrubbing |
| `aun-i18n` | Translation bundles, plural rules, locale switching and bidi helpers. Not wired into the FFI yet; the apps localise natively |
| `aun-ffi` | The only crate that uses UniFFI: facade objects, records, callback traits and `AunError` for everything above |

## How the apps talk to it

- One UniFFI namespace, `aun_core`: Swift module `AunCore`, Kotlin package `net.alummahnow.core`, C# namespace `AlUmmahNow.Core`. `uniffi` is pinned to `=0.31.0` to match `uniffi-bindgen-cs`.
- Objects with state cross by handle: `ApiClient`, `AuthManager`, `DeviceLogin`, `UploadEngine`, `OfflineQueue`, `OfflineDownloadStore`, `OfflineSyncEngine`, `PlayerMachine`, `TelemetryClient`, `UpdateChecker`, `ModelStore`, `MediaCancel`. Plain data crosses as records.
- Every exported function returns `Result<_, AunError>` unless it cannot fail. No panic crosses the boundary.
- The app implements the callback traits natively: `SecureStorage` (Keychain, Keystore, Credential Locker or libsecret), `TokenSource`, `Connectivity`, `UploadSource` and `UploadSourceOpener` (platform streams), `UploadListener`, `AuthListener`, `SyncChangeListener`, `MediaProgress`, `SelfTestListener`.
- Async Rust becomes `async` Swift, `suspend` Kotlin and `Task` C#. Timestamps are `i64` Unix milliseconds and durations `u64` milliseconds at the boundary.
- Feature flags: `aun-media/whisper`, `whisper-metal`, `whisper-vulkan` (on-device transcription), `aun-media/http-download`, `aun-upload/watch` (desktop folder watch), `aun-ffi/cli` (the bindings generator).

## Layout

```
Cargo.toml                 workspace, shared versions, lints (unwrap denied, unsafe denied)
crates/                    the 13 crates above; every crate has unit tests, network code uses wiremock
crates/aun-ffi/uniffi.toml  bindings configuration (module, package and namespace names)
spec/openapi/api-videos.json   pinned api-videos contract the client is generated from
spec/app-updates/          version precedence cases and signed manifest fixtures
schemas/                   JSON schemas: EDL project format, i18n bundles
tools/codegen/             OpenAPI → Rust generator (Python 3, stdlib only)
apple/                     Swift package sources (AunCore) and the Swift smoke test
bindings/swift|kotlin|csharp   generated bindings (git-ignored) + the Kotlin Gradle project and the C# projects
Package.swift              Swift Package manifest (release tags X.Y.Z carry the XCFramework URL and checksum)
scripts/                   build-xcframework.sh, build-android.sh, gen-bindings.sh, swiftpm-release-tag.sh
docs/                      PLAN, RELEASING, MEDIA, SYNC, PLAYER_BEHAVIOUR, MODELS, security
```

## Develop

Needs stable Rust (`rust-toolchain.toml`; MSRV 1.88, edition 2024) with `rustfmt` and `clippy`. The transcription features also need `cmake` and a C++ toolchain. `cargo-deny` runs the licence policy. The bindings need Xcode (Swift), JDK 17 and an Android SDK/NDK with `cargo-ndk` (Kotlin), and .NET 8 with `uniffi-bindgen-cs v0.11.1+v0.31.0` (C#).

The same commands CI runs (`.github/workflows/ci.yml`):

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo deny check licenses bans sources
cargo test --workspace --all-targets
cargo test --workspace --doc
```

Generated code must match its source:

```sh
python3 tools/codegen/openapi_to_rust.py spec/openapi/api-videos.json crates/aun-api/src/generated.rs
cargo fmt -p aun-api && git diff --exit-code crates/aun-api/src/generated.rs
scripts/gen-bindings.sh swift
diff -u apple/Sources/AunCore/AunCore.swift bindings/swift/generated/AunCore.swift
```

Binding smoke tests:

```sh
# macOS only
scripts/build-xcframework.sh --macos-only && AUN_LOCAL_XCFRAMEWORK=1 swift test
# Kotlin, JVM only (set AUN_SKIP_ANDROID=1 without an Android SDK)
scripts/gen-bindings.sh kotlin && (cd bindings/kotlin && AUN_SKIP_ANDROID=1 ./gradlew --no-daemon :jvm-smoke:test)
# C#
scripts/gen-bindings.sh csharp && dotnet test bindings/csharp/AlUmmahNow.Core.Tests
```

Real transcription (`media.yml`, needs `cmake`, `clang`, `espeak-ng` and a whisper model):

```sh
cargo test --release -p aun-media --features whisper --test whisper_inference -- --ignored --test-threads=1
```

Set `AUN_WHISPER_MODEL` to a `ggml-*.bin` model, `AUN_CLIP_EN` and `AUN_CLIP_AR` to 16 kHz WAV clips and `AUN_EXPECT_BACKEND=CPU`. The `whisper-vulkan` and `whisper-metal` variants run the same test.

To build against local changes in Swift, run `scripts/build-xcframework.sh` (macOS only) and build with `AUN_LOCAL_XCFRAMEWORK=1`; for the AAR's native libraries, `scripts/build-android.sh` with `ANDROID_NDK_HOME` set to an NDK.

## CI and releases

- **`ci.yml`** (every pull request and push to `main`): fmt, clippy, `cargo deny`, bindings drift; tests on Ubuntu, macOS and Windows; the Swift, Kotlin and C# smoke tests; `build.yml` with `publish: false`, which cross-builds and packages every target without publishing.
- **`media.yml`** (when `aun-media` or the build files change): real whisper inference with the tiny model on CPU, on the Vulkan build with and without a loader, and on the Metal build.
- **`release.yml`** (a `vX.Y.Z` or `vX.Y.Z-rc.N` tag on a commit on `main`; never by hand):
  1. `verify`: the tag is on `main`, equals `workspace.package.version` in `Cargo.toml`, and `CHANGELOG.md` has a `[X.Y.Z]` section.
  2. `build.yml` with `publish: true`: every target, the AAR to GitHub Packages Maven, the NuGet package to GitHub Packages.
  3. The GitHub release with the XCFramework, Swift sources, AAR, `.nupkg`, bindings sources and `SHA256SUMS.txt`. A version with a suffix is marked as a pre-release.
  4. `scripts/swiftpm-release-tag.sh` makes a release-only commit that sets the XCFramework version and checksum in `Package.swift`, tags it `X.Y.Z` and pushes only that tag. Nothing is ever pushed to `main`.

Published `vX.Y.Z` tags are never moved. A bad release is fixed with a new version. `CHANGELOG.md` keeps an **Unreleased** section; a breaking FFI change goes under **Breaking**.

## Connections

- **AlUmmahNow** (the videos platform): the api-videos OpenAPI contract this client is generated from, the TUS proxy uploads go through, the app-config endpoint that app-update checks read, and `@al-ummah/shared-types compareAppVersions`, which shares the version precedence in `spec/app-updates`.
- **AlUmmahNowAuth**: the OAuth 2 + PKCE and device-flow issuer that `aun-auth` signs in against.
- **AlUmmahNowApple**, **AlUmmahNowAndroid**, **AlUmmahNowDesktop**: the three consumers, each through its package manager above.
- **AlUmmahNowTools**: the staff import app consumes the NuGet package for sign-in and on-device transcription.

## Licence

There is no licence file. `Cargo.toml` declares `license = "UNLICENSED"` and `publish = false`: the code is not licensed for reuse. `deny.toml` holds the allow-list of licences for dependencies (`cargo deny check licenses`). Security reports go through GitHub's private vulnerability reporting; see [`SECURITY.md`](SECURITY.md).

## Links

- Al Ummah Now: [www.alummahnow.net](https://www.alummahnow.net) and [videos.alummahnow.net](https://videos.alummahnow.net)
- How it is built: [alummahnow.dev](https://alummahnow.dev)
- Documentation for every repository: [AlUmmahNowWiki](https://github.com/Al-Ummah-Now/AlUmmahNowWiki)
