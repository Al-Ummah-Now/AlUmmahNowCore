import XCTest
@testable import AunCore

/// Proves sync calls, async calls, errors and callbacks cross the FFI boundary from Swift.
final class SmokeTests: XCTestCase {
    func testVersion() {
        XCTAssertFalse(coreVersion().isEmpty)
    }

    func testAsyncEcho() async {
        let out = await selftestAsyncEcho(message: "سلام", delayMs: 5)
        XCTAssertEqual(out, String("سلام".reversed()))
    }

    func testErrorsMapToAunError() {
        XCTAssertThrowsError(try selftestThrow(kind: "rate_limited")) { error in
            guard case AunError.RateLimited(let retryAfterMs) = error else {
                return XCTFail("unexpected \(error)")
            }
            XCTAssertEqual(retryAfterMs, 1500)
        }
    }

    final class Listener: SelfTestListener, @unchecked Sendable {
        private let lock = NSLock()
        private(set) var indices: [UInt32] = []
        func onEvent(index: UInt32, message: String) {
            lock.lock(); indices.append(index); lock.unlock()
        }
    }

    func testCallbacks() async {
        let listener = Listener()
        let n = await selftestCallbacks(listener: listener, count: 4)
        XCTAssertEqual(n, 4)
        XCTAssertEqual(listener.indices, [0, 1, 2, 3])
    }

    final class MemoryStorage: SecureStorage, @unchecked Sendable {
        private let lock = NSLock()
        private var items: [String: Data] = [:]
        func get(key: String) throws -> Data? { lock.lock(); defer { lock.unlock() }; return items[key] }
        func set(key: String, value: Data) throws { lock.lock(); items[key] = value; lock.unlock() }
        func delete(key: String) throws { lock.lock(); items[key] = nil; lock.unlock() }
        func list(prefix: String) throws -> [String] {
            lock.lock(); defer { lock.unlock() }; return items.keys.filter { $0.hasPrefix(prefix) }.sorted()
        }
    }

    func testSecureStorageAdapter() throws {
        let bytes = try selftestSecureStorage(storage: MemoryStorage())
        XCTAssertEqual(String(data: bytes, encoding: .utf8), "سلام")
    }

    final class Offline: Connectivity, @unchecked Sendable {
        func current() -> NetworkState { NetworkState(online: false, metered: true) }
    }

    func testConnectivityAdapter() {
        XCTAssertEqual(selftestConnectivity(connectivity: Offline()), NetworkState(online: false, metered: true))
    }

    func testTenants() throws {
        let tenant = try Tenant(config: TenantConfig(id: "testbrand", auth: "auth.testbrand.test", api: "api.testbrand.test"))
        XCTAssertEqual(tenant.authUrl(), "https://auth.testbrand.test")
        XCTAssertEqual(try tenant.path(path: "/data/uploads"), "/data/aun-tenants/testbrand/uploads")
        let config = AuthConfig(issuer: tenant.authUrl(), clientId: "c", redirectUri: "app://cb", scopes: [], authorizationEndpoint: nil, tokenEndpoint: nil, deviceAuthorizationEndpoint: nil)
        let auth = try AuthManager.forTenant(tenant: tenant, config: config, storage: MemoryStorage())
        XCTAssertEqual(auth.tenantId(), "testbrand")
        XCTAssertThrowsError(try tenant.checkToken(token: "opaque")) { error in
            guard case AunError.Unauthorized(let code, _) = error else { return XCTFail("unexpected \(error)") }
            XCTAssertEqual(code, "wrong_tenant")
        }
    }

    func testApiClientSurface() async throws {
        XCTAssertTrue(apiOperations().contains { $0.path == "/api/videos/upload/initiate" })
        let client = try ApiClient(
            config: ApiClientConfig(baseUrl: "http://127.0.0.1:9", userAgent: "smoke", locale: "ar", timeoutMs: 2000, maxAttempts: 1),
            tokens: nil
        )
        do {
            _ = try await client.request(call: ApiCall(operationId: "get_GetI18nConfigEndpoint", pathParams: [:], query: [:], headers: [:], bodyJson: nil, idempotencyKey: nil))
            XCTFail("expected an error")
        } catch AunError.Network {
        } catch AunError.InvalidInput {
        }
    }

    func testAuthManagerSurface() async throws {
        let auth = try AuthManager(
            config: AuthConfig(issuer: "https://auth.example.invalid", clientId: "viewer-mobile",
                               redirectUri: "alummahnow://auth/callback", scopes: ["openid"],
                               authorizationEndpoint: nil, tokenEndpoint: nil, deviceAuthorizationEndpoint: nil),
            storage: MemoryStorage()
        )
        let req = try auth.beginLogin()
        XCTAssertTrue(req.url.contains("code_challenge_method=S256"))
        let stepUp = try auth.beginLoginWithPrompt(prompt: .stepUp(maxAgeSeconds: 900))
        XCTAssertTrue(stepUp.url.contains("prompt=login"))
        XCTAssertTrue(stepUp.url.contains("max_age=900"))
        XCTAssertTrue(try auth.accounts().isEmpty)
        let token = try await auth.accessToken()
        XCTAssertNil(token)
        let missingAccountToken = try await auth.tokenForAccount(userId: "missing", forceRefresh: true)
        XCTAssertNil(missingAccountToken)
        do {
            _ = try await auth.beginDeviceLogin()
            XCTFail("expected Unsupported")
        } catch AunError.Unsupported {
        }
    }

    func testUploadEngineSurface() throws {
        let client = try ApiClient(
            config: ApiClientConfig(baseUrl: "http://127.0.0.1:9", userAgent: "smoke", locale: nil, timeoutMs: 2000, maxAttempts: 1),
            tokens: nil
        )
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString).path
        let config = uploadConfigDefault()
        XCTAssertEqual(config.maxParallel, 3)
        let engine = try UploadEngine(client: client, storeDir: dir, accountId: "u1", config: config, connectivity: nil)
        XCTAssertTrue(try engine.list().isEmpty)
        let request = UploadRequest(filePath: "/nonexistent/clip.mp4", title: "درس", description: nil, mimeType: nil,
                                    channelId: nil, isPublic: nil, tags: nil, category: nil,
                                    titleLocalized: [:], descriptionLocalized: [:], priority: 0)
        XCTAssertThrowsError(try engine.enqueue(request: request)) { error in
            guard case AunError.InvalidInput = error else { return XCTFail("\(error)") }
        }
        engine.setBandwidthLimit(bytesPerSec: 1_000_000)
        engine.shutdown()
    }

    final class MemoryUploadSource: UploadSource {
        func size() -> UInt64 { 3 }
        func fingerprint() -> String { "version-1" }
        func readAt(offset: UInt64, len: UInt64) -> Data {
            let start = Int(min(offset, 3))
            let count = Int(min(len, UInt64(3 - start)))
            return Data([1, 2, 3][start..<(start + count)])
        }
    }

    final class MemoryUploadOpener: UploadSourceOpener {
        func reopen(sourceId: String) -> UploadSource {
            XCTAssertEqual(sourceId, "content://test/video")
            return MemoryUploadSource()
        }
    }

    func testUploadStreamCallbacks() throws {
        let client = try ApiClient(
            config: ApiClientConfig(baseUrl: "http://127.0.0.1:9", userAgent: "smoke", locale: nil, timeoutMs: 2000, maxAttempts: 1),
            tokens: nil
        )
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let engine = try UploadEngine.withSourceOpener(
            client: client, storeDir: dir.path, accountId: "u1", config: uploadConfigDefault(),
            connectivity: Offline(), sourceOpener: MemoryUploadOpener()
        )
        defer {
            engine.shutdown()
            try? FileManager.default.removeItem(at: dir)
        }
        let request = UploadRequest(filePath: "picked.mp4", title: "درس", description: nil, mimeType: nil,
                                    channelId: nil, isPublic: nil, tags: nil, category: nil,
                                    titleLocalized: [:], descriptionLocalized: [:], priority: 0)
        let id = try engine.enqueueStream(request: request, sourceId: "content://test/video")
        XCTAssertEqual(try engine.list().map { $0.id }, [id])
    }

    func testMediaSurface() async throws {
        XCTAssertGreaterThanOrEqual(edlSchemaVersion(), 1)
        XCTAssertTrue(transcriptionModelCatalog().contains { $0.tier == .tiny })
        let stamps = mediaSelectThumbnailTimestamps(durationMs: 60_000, scenes: [], config: thumbnailConfigDefault())
        XCTAssertFalse(stamps.isEmpty)
        let vtt = try transcriptToWebvtt(
            transcriptJson: #"{"language":"ar","segments":[{"start_ms":0,"end_ms":1500,"text":"بسم الله","words":[]}]}"#,
            options: subtitleOptionsDefault())
        XCTAssertTrue(vtt.hasPrefix("WEBVTT"))
        do {
            _ = try await mediaProbeJson(path: "/nonexistent.mp4")
            XCTFail("expected an error")
        } catch is AunError {}
    }

    func testSearchHelpers() {
        XCTAssertEqual(normalizeSearchText(text: "أحمد"), "احمد")
        let ranges = searchHighlightRanges(text: "أحمد", query: "احم")
        XCTAssertEqual(ranges.map { [$0.start, $0.end] }, [[0, 3]])
        XCTAssertEqual(recentSearchesAdd(recent: ["احمد"], query: "أحمد", capacity: 20), ["أحمد"])
        let groups = groupSearchSuggestions(suggestions: [
            SearchSuggestion(text: "ق", kind: .channel, id: "c1", thumbnailUrl: nil, subtitle: nil,
                             verified: true, count: nil, metadataJson: nil, opensItem: true),
        ])
        XCTAssertEqual(groups.first?.kind, .channel)
        XCTAssertEqual(localizedPlaylistText(base: "Lessons", localized: ["ar": " دروس "], locale: "ar-SA"), "دروس")
    }
}
