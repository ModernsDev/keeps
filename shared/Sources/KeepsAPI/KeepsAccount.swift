import AuthenticationServices
import CryptoKit
import Foundation
import OSLog

public struct KeepsCloudLibrary: Codable, Identifiable, Equatable, Sendable {
    public var id, name, libraryID, familyID: String
    public var baseURL: URL
    public var configuration: KeepsConfiguration {
        KeepsConfiguration(baseURL: baseURL, libraryID: libraryID, cloudLibraryID: id)
    }
}

public struct KeepsFamily: Codable, Identifiable, Equatable, Sendable {
    public var id, name: String
    public var members: [String]
}

public struct KeepsDirectoryListing: Codable, Equatable, Sendable {
    public var account: KeepsAccountInfo
    public var families: [KeepsFamily]
    public var libraries: [KeepsCloudLibrary]
}

public struct KeepsAccountInfo: Codable, Equatable, Sendable {
    public var id, email: String
}

extension KeepsConfiguration {
    func authorization(account: KeepsAccount = .shared) async throws -> String? {
        if let cloudLibraryID {
            do { return try await account.accessToken(cloudLibraryID: cloudLibraryID) }
            catch KeepsAccount.Failure.unavailable(let status) { throw KeepsAPIError.http(status, "登录服务暂时不可用。") }
            catch is DecodingError { throw URLError(.cannotParseResponse) }
        }
        return accessCredential?.isEmpty == false ? accessCredential : nil
    }
}

public actor KeepsAccount {
    public static let shared = KeepsAccount(session: URLSession(configuration: .ephemeral), credentials: KeepsKeychain())
    public static let callbackScheme = "keeps-auth"
    private static let base = URL(string: "https://keeps.moderns.dev")!
    private static let key = "cloud-session"
    private static let logger = Logger(subsystem: "local.keeps", category: "account")

    public enum Failure: LocalizedError, Equatable {
        case cancelled, unauthorized, loginFailed, expired, unavailable(Int)

        public var errorDescription: String? {
            switch self {
            case .cancelled: "已取消登录。"
            case .unauthorized: "此账户无权访问该资料库。"
            case .loginFailed: "登录失败，请重试。"
            case .expired: "会话已失效，请重新登录。"
            case .unavailable(let status): "登录服务请求失败（HTTP \(status)）。"
            }
        }
    }

    private struct Login: Codable {
        let sessionToken: String
        let account: KeepsAccountInfo
    }

    private struct Token: Codable {
        let accessToken: String
        let expiresAt: Int64
    }

    private struct Session: Codable {
        let login: Login
        var tokens: [String: Token] = [:]
    }

    private let session: URLSession
    private let credentials: any KeepsCredentialStore
    private let now: @Sendable () -> Date
    private var cached: Session?
    private var refreshes: [String: Task<String, Error>] = [:]
    private var loginAttempt: String?
    private var retryAfter: [String: Date] = [:]

    init(session: URLSession, credentials: any KeepsCredentialStore, now: @escaping @Sendable () -> Date = Date.init) {
        self.session = session
        self.credentials = credentials
        self.now = now
    }

    private func load() throws -> Session? {
        if let cached { return cached }
        guard let data = try credentials.read(Self.key) else { return nil }
        cached = try JSONDecoder().decode(Session.self, from: data)
        return cached
    }

    private func save(_ value: Session?) throws {
        try credentials.write(try value.map { try JSONEncoder().encode($0) }, for: Self.key)
        if cached?.login.sessionToken != value?.login.sessionToken {
            for task in refreshes.values { task.cancel() }
            refreshes.removeAll()
            retryAfter.removeAll()
        }
        cached = value
    }

    public func current() throws -> KeepsAccountInfo? {
        try load()?.login.account
    }

    public func signIn(authenticate: @Sendable (URL) async throws -> URL) async throws -> KeepsDirectoryListing {
        let state = Self.nonce()
        let verifier = Self.nonce()
        let challenge = Self.base64URL(Data(SHA256.hash(data: Data(verifier.utf8))))
        let start = Self.base.appendingPathComponent("auth/start").appending(queryItems: [
            URLQueryItem(name: "state", value: state), URLQueryItem(name: "code_challenge", value: challenge)
        ])
        loginAttempt = state
        defer { if loginAttempt == state { loginAttempt = nil } }
        let callback: URL
        do { callback = try await authenticate(start) }
        catch let error as ASWebAuthenticationSessionError where error.code == .canceledLogin { throw Failure.cancelled }
        catch is CancellationError { throw Failure.cancelled }
        catch { throw Failure.loginFailed }
        guard loginAttempt == state, !Task.isCancelled else { throw Failure.cancelled }
        guard let url = URLComponents(url: callback, resolvingAgainstBaseURL: false),
              url.scheme == Self.callbackScheme, url.host == "callback", url.path.isEmpty,
              url.user == nil, url.password == nil, url.port == nil, url.fragment == nil,
              let items = url.queryItems,
              items.filter({ $0.name == "state" }).map(\.value) == [state] else { throw Failure.loginFailed }
        let result = items.filter { $0.name == "code" || $0.name == "error" }
        guard result.count == 1, let value = result[0].value, !value.isEmpty else { throw Failure.loginFailed }
        if result[0].name == "error" {
            switch value {
            case "access_denied": throw Failure.cancelled
            case "not_authorized": throw Failure.unauthorized
            default: throw Failure.loginFailed
            }
        }
        let body = try JSONEncoder().encode(["code": value, "codeVerifier": verifier])
        let data = try await request("auth/token", method: "POST", body: body)
        guard loginAttempt == state, !Task.isCancelled else { throw Failure.cancelled }
        guard let login = try? JSONDecoder().decode(Login.self, from: data), !login.sessionToken.isEmpty else {
            throw Failure.loginFailed
        }
        try save(Session(login: login))
        return try await directory()
    }

    private static func nonce() -> String {
        base64URL(Data((0..<32).map { _ in UInt8.random(in: .min ... .max) }))
    }

    private static func base64URL(_ data: Data) -> String {
        data.base64EncodedString().replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_").replacingOccurrences(of: "=", with: "")
    }

    public func directory() async throws -> KeepsDirectoryListing {
        guard let login = try load()?.login else { throw Failure.expired }
        let data = try await request("v1/libraries", bearer: login.sessionToken)
        return try JSONDecoder().decode(KeepsDirectoryListing.self, from: data)
    }

    public func accessToken(cloudLibraryID id: String) async throws -> String {
        guard let current = try load() else { throw Failure.expired }
        let remaining = current.tokens[id].map { Double($0.expiresAt) - now().timeIntervalSince1970 } ?? 0
        if let token = current.tokens[id], remaining > 0 {
            if remaining <= 12 * 3600, retryAfter[id].map({ now() >= $0 }) ?? true {
                _ = refreshTask(id, bearer: current.login.sessionToken)
            }
            return token.accessToken
        }
        return try await refreshTask(id, bearer: current.login.sessionToken).value
    }

    private func refreshTask(_ id: String, bearer: String) -> Task<String, Error> {
        if let task = refreshes[id] { return task }
        let task = Task {
            defer { if cached?.login.sessionToken == bearer { refreshes[id] = nil } }
            return try await refresh(id, bearer: bearer)
        }
        refreshes[id] = task
        return task
    }

    private func refresh(_ id: String, bearer: String) async throws -> String {
        guard !id.isEmpty, !id.contains("/"), id != ".", id != ".." else { throw KeepsAPIError.invalidConfiguration }
        do {
            let data = try await request("v1/libraries/\(id)/token", method: "POST", bearer: bearer, timeout: 10)
            let token = try JSONDecoder().decode(Token.self, from: data)
            guard !token.accessToken.isEmpty, Double(token.expiresAt) > now().timeIntervalSince1970 else { throw Failure.loginFailed }
            try update(token, id: id, bearer: bearer)
            retryAfter[id] = nil
            return token.accessToken
        } catch {
            guard cached?.login.sessionToken == bearer else { throw Failure.expired }
            if case Failure.unauthorized = error { try update(nil, id: id, bearer: bearer) }
            retryAfter[id] = now().addingTimeInterval(300)
            Self.logger.error("续期资料库令牌失败：\(String(reflecting: error), privacy: .public)")
            throw error
        }
    }

    private func update(_ token: Token?, id: String, bearer: String) throws {
        guard var current = cached, current.login.sessionToken == bearer else { throw Failure.expired }
        current.tokens[id] = token
        try save(current)
    }

    public func signOut() async throws {
        loginAttempt = nil
        guard let bearer = try load()?.login.sessionToken else { return }
        try save(nil)
        _ = try await request("auth/signout", method: "POST", bearer: bearer, requiresSession: false)
    }

    private func request(_ path: String, method: String = "GET", body: Data? = nil, bearer: String? = nil, timeout: TimeInterval = 30, requiresSession: Bool = true) async throws -> Data {
        var request = URLRequest(url: Self.base.appendingPathComponent(path), cachePolicy: .reloadIgnoringLocalCacheData, timeoutInterval: timeout)
        request.httpMethod = method
        if let body {
            request.httpBody = body
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        }
        if let bearer {
            guard !requiresSession || cached?.login.sessionToken == bearer else { throw Failure.expired }
            request.setValue("Bearer \(bearer)", forHTTPHeaderField: "Authorization")
        }
        let (data, response) = try await session.data(for: request, delegate: KeepsRequestDelegate.sameOrigin)
        if requiresSession, let bearer, cached?.login.sessionToken != bearer { throw Failure.expired }
        guard let http = response as? HTTPURLResponse else { throw Failure.loginFailed }
        switch http.statusCode {
        case 200, 204: return data
        case 401:
            if requiresSession, bearer != nil { try save(nil) }
            throw Failure.expired
        case 404: throw Failure.unauthorized
        case 400: throw Failure.loginFailed
        default: throw Failure.unavailable(http.statusCode)
        }
    }
}
