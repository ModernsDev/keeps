import CryptoKit
import Foundation
import os
import Testing
@testable import KeepsAPI

final class MemoryCredentials: KeepsCredentialStore {
    private let values = OSAllocatedUnfairLock(initialState: [String: Data]())
    func read(_ account: String) -> Data? { values.withLock { $0[account] } }
    func write(_ data: Data?, for account: String) { values.withLock { $0[account] = data } }
}

private final class AccountFixture: Sendable {
    let credentials = MemoryCredentials()
    let time = OSAllocatedUnfairLock(initialState: 1_000_000)
    let status = OSAllocatedUnfairLock(initialState: 200)
    let count = OSAllocatedUnfairLock(initialState: 0)
    let challenge = OSAllocatedUnfairLock(initialState: "")
    let session: URLSession
    let bearer = UUID().uuidString

    init() {
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [StubProtocol.self]
        session = URLSession(configuration: config)
        StubProtocol.register(host: "keeps.moderns.dev") { [unowned self] request in
            #expect(request.url?.scheme == "https")
            let path = request.url!.path
            if path == "/auth/token" {
                #expect(request.httpMethod == "POST")
                #expect(request.value(forHTTPHeaderField: "Content-Type") == "application/json")
                let fields = try JSONDecoder().decode([String: String].self, from: request.bodyData)
                #expect(fields["code"] == "once")
                let verifier = try #require(fields["codeVerifier"])
                #expect(verifier.count == 43)
                let hash = Data(SHA256.hash(data: Data(verifier.utf8))).base64EncodedString()
                    .replacingOccurrences(of: "+", with: "-").replacingOccurrences(of: "/", with: "_")
                    .replacingOccurrences(of: "=", with: "")
                #expect(hash == challenge.withLock { $0 })
                return (200, """
                {"sessionToken":"\(bearer)","account":{"id":"account","email":""}}
                """)
            }
            #expect(request.value(forHTTPHeaderField: "Authorization") == "Bearer " + bearer)
            if path == "/v1/libraries" {
                #expect(request.httpMethod == "GET")
                return (200, """
                {"account":{"id":"account","email":""},"families":[{"id":"f","name":"Family","members":[]}],
                 "libraries":[{"id":"cloud","name":"Photos","libraryID":"main","baseURL":"https://library.invalid/api","familyID":"f"}]}
                """)
            }
            #expect(request.httpMethod == "POST")
            let status = self.status.withLock { $0 }
            if path == "/auth/signout" {
                #expect(credentials.read("cloud-session") == nil)
                if status == 0 { throw URLError(.notConnectedToInternet) }
                return (204, "")
            }
            #expect(path == "/v1/libraries/cloud/token")
            let n = count.withLock { $0 += 1; return $0 }
            if status == 0 { throw URLError(.notConnectedToInternet) }
            guard status == 200 else { return (status, #"{"detail":{"code":"error","message":""}}"#) }
            let expires = time.withLock { $0 + 86400 }
            return (200, """
            {"accessToken":"issued-\(n)","expiresAt":\(expires)}
            """)
        }
    }

    deinit {
        StubProtocol.remove(host: "keeps.moderns.dev")
        session.invalidateAndCancel()
    }

    func account() -> KeepsAccount {
        KeepsAccount(session: session, credentials: credentials, now: { [time] in
            time.withLock { Date(timeIntervalSince1970: Double($0)) }
        })
    }

    func settle(_ condition: () async throws -> Bool) async throws {
        for _ in 0..<200 {
            if try await condition() { return }
            try await Task.sleep(for: .milliseconds(10))
        }
        Issue.record("Background refresh did not settle")
    }

    func login(_ account: KeepsAccount) async throws -> KeepsConfiguration {
        let listing = try await account.signIn { start in
            #expect(start.host == "keeps.moderns.dev")
            #expect(start.path == "/auth/start")
            let items = try #require(URLComponents(url: start, resolvingAgainstBaseURL: false)?.queryItems)
            let state = try #require(items.first { $0.name == "state" }?.value)
            let hash = try #require(items.first { $0.name == "code_challenge" }?.value)
            #expect(state.count == 43)
            #expect(state != hash)
            self.challenge.withLock { $0 = hash }
            return URL(string: "keeps-auth://callback?code=once&state=\(state)")!
        }
        #expect(try await account.current() == listing.account)
        #expect(listing.libraries.first?.familyID == listing.families.first?.id)
        return try #require(listing.libraries.first?.configuration)
    }
}

@Suite(.serialized)
struct KeepsAccountTests {
    @Test func rejectsInvalidCallbacksBeforeExchangingCode() async throws {
        let fixture = AccountFixture()
        let account = fixture.account()
        let cases: [(String, KeepsAccount.Failure)] = [
            ("other://callback?code=once&state=STATE", .loginFailed),
            ("keeps-auth://other?code=once&state=STATE", .loginFailed),
            ("keeps-auth://callback?code=once&state=wrong", .loginFailed),
            ("keeps-auth://callback?code=once&state=STATE&state=wrong", .loginFailed),
            ("keeps-auth://callback?error=access_denied&state=wrong", .loginFailed),
            ("keeps-auth://callback?error=access_denied&state=STATE", .cancelled),
            ("keeps-auth://callback?error=not_authorized&state=STATE", .unauthorized),
            ("keeps-auth://callback?error=login_failed&state=STATE", .loginFailed)
        ]
        for (template, failure) in cases {
            await #expect(throws: failure) {
                try await account.signIn { start in
                    let items = URLComponents(url: start, resolvingAgainstBaseURL: false)?.queryItems
                    let state = try #require(items?.first { $0.name == "state" }?.value)
                    return URL(string: template.replacingOccurrences(of: "STATE", with: state))!
                }
            }
        }
        #expect(try await account.current() == nil)
    }

    @Test func rotationCoalescesAtTwelveHoursAndPreservesCatalogAndRequestScope() async throws {
        let fixture = AccountFixture()
        let account = fixture.account()
        let configuration = try await fixture.login(account)
        #expect(configuration.accessCredential == nil)
        #expect(configuration.cacheIdentity == "cloud")
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: root) }
        let catalog = try KeepsLibraryDatabase(configuration: configuration, rootDirectory: root)
        try catalog.completeSync(revision: 42, isStable: true)
        #expect(try await account.accessToken(cloudLibraryID: "cloud") == "issued-1")
        fixture.time.withLock { $0 += 43199 }
        let restarted = fixture.account()
        #expect(try await restarted.accessToken(cloudLibraryID: "cloud") == "issued-1")
        fixture.time.withLock { $0 += 1 }
        try await withThrowingTaskGroup(of: String.self) { group in
            for _ in 0..<24 {
                group.addTask { try await restarted.accessToken(cloudLibraryID: "cloud") }
            }
            for try await value in group { #expect(["issued-1", "issued-2"].contains(value)) }
        }
        try await fixture.settle { try await restarted.accessToken(cloudLibraryID: "cloud") == "issued-2" }
        #expect(fixture.count.withLock { $0 } == 2)
        StubProtocol.register(host: "library.invalid") { request in
            #expect(request.value(forHTTPHeaderField: "Authorization") == "Bearer issued-2")
            switch request.url!.path {
            case "/api/libraries/main/counts": return (200, #"{"all":3,"trashed":0,"picked":0}"#)
            case "/api/libraries/main/offline-rebuild": return (503, "")
            default: Issue.record("Unexpected NAS request"); return (400, "")
            }
        }
        defer { StubProtocol.remove(host: "library.invalid") }
        let client = KeepsClient(configuration: configuration, session: fixture.session, account: restarted)
        #expect(try await client.counts().all == 3)
        let rebuild = KeepsOfflineRebuild(session: fixture.session, account: restarted)
        do {
            _ = try await rebuild.run(configuration: configuration, databaseRoot: root)
            Issue.record("Expected failed rebuild")
        } catch KeepsAPIError.http(503, _) {}
        let reopened = try KeepsLibraryDatabase(configuration: client.configuration, rootDirectory: root)
        #expect(catalog.fileURL == reopened.fileURL)
        #expect(try reopened.revision == 42)
    }

    @Test func signedMediaDoesNotForwardBearerOrRefreshForPlaybackURL() async throws {
        let fixture = AccountFixture()
        let account = fixture.account()
        let configuration = try await fixture.login(account)
        let client = KeepsClient(configuration: configuration, session: fixture.session, account: account)
        let id = UUID()
        StubProtocol.register(host: "library.invalid") { request in
            #expect(request.value(forHTTPHeaderField: "Authorization") == "Bearer issued-1")
            if request.url!.path.hasSuffix("/playback") {
                return (200, #"{"playbackURL":"https://media.invalid/derivatives/local-playback/item","expiresAt":2000000000}"#)
            }
            #expect(request.url!.path == "/api/derivatives/\(id.uuidString)")
            return (200, #"{"downloadURL":"https://media.invalid/image","width":2,"height":2,"version":"1"}"#)
        }
        StubProtocol.register(host: "media.invalid") { request in
            #expect(request.value(forHTTPHeaderField: "Authorization") == nil)
            return (200, "preview")
        }
        let file = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer {
            StubProtocol.remove(host: "library.invalid")
            StubProtocol.remove(host: "media.invalid")
            try? FileManager.default.removeItem(at: file)
        }
        try await client.downloadPreview(assetID: id, role: .preview, to: file)
        #expect(try Data(contentsOf: file) == Data("preview".utf8))
        fixture.time.withLock { $0 += 43200 }
        fixture.status.withLock { $0 = 503 }
        let playback = try await client.videoPlayback(assetID: id, contentHash: String(repeating: "a", count: 64))
        #expect(playback.playbackURL == configuration.baseURL.appendingPathComponent("derivatives/local-playback/item"))
        try await fixture.settle { fixture.count.withLock { $0 } == 2 }
    }

    @Test(arguments: [0, 503, 401, 404, 400])
    func refreshFailure(status: Int) async throws {
        let fixture = AccountFixture()
        let account = fixture.account()
        _ = try await fixture.login(account)
        _ = try await account.accessToken(cloudLibraryID: "cloud")
        fixture.time.withLock { $0 += 43201 }
        fixture.status.withLock { $0 = status }
        let restarted = fixture.account()
        #expect(try await restarted.accessToken(cloudLibraryID: "cloud") == "issued-1")
        try await fixture.settle { fixture.count.withLock { $0 } == 2 }
        switch status {
        case 401:
            try await fixture.settle { try await restarted.current() == nil }
            await #expect(throws: KeepsAccount.Failure.expired) { try await restarted.accessToken(cloudLibraryID: "cloud") }
            #expect(try await fixture.account().current() == nil)
        case 404:
            try await fixture.settle { (try? await restarted.accessToken(cloudLibraryID: "cloud")) == nil }
            await #expect(throws: KeepsAccount.Failure.unauthorized) { try await restarted.accessToken(cloudLibraryID: "cloud") }
            #expect(try await restarted.current()?.id == "account")
        default:
            try await Task.sleep(for: .milliseconds(50))
            #expect(try await restarted.accessToken(cloudLibraryID: "cloud") == "issued-1")
            #expect(fixture.count.withLock { $0 } == 2)
            fixture.time.withLock { $0 += 43199 }
            let configuration = KeepsConfiguration(baseURL: URL(string: "https://library.invalid")!, libraryID: "main", cloudLibraryID: "cloud")
            do {
                _ = try await configuration.authorization(account: restarted)
                Issue.record("Expected expired token failure")
            } catch KeepsAPIError.http(503, _) { #expect(status == 503) }
            catch is URLError { #expect(status == 0) }
            catch KeepsAccount.Failure.loginFailed { #expect(status == 400) }
        }
    }

    @Test(arguments: [true, false])
    func signOutClearsLocalSessionEvenWhenOffline(offline: Bool) async throws {
        let fixture = AccountFixture()
        let account = fixture.account()
        _ = try await fixture.login(account)
        _ = try await account.accessToken(cloudLibraryID: "cloud")
        if offline {
            fixture.status.withLock { $0 = 0 }
            await #expect(throws: URLError.self) { try await account.signOut() }
        } else {
            try await account.signOut()
        }
        #expect(try await fixture.account().current() == nil)
        await #expect(throws: KeepsAccount.Failure.expired) { try await account.accessToken(cloudLibraryID: "cloud") }
    }
}
