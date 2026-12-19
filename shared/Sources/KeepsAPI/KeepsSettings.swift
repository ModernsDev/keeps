import CryptoKit
import Foundation
import Security

extension KeepsConfiguration {
    var offlineRebuildKey: String { storageKey(separator: "\n") }
    public var aiCullingKey: String { storageKey(separator: "|") }

    private func storageKey(separator: String) -> String {
        let identity = [baseURL.absoluteString, libraryID, cacheIdentity].joined(separator: separator)
        return SHA256.hash(data: Data(identity.utf8)).map { String(format: "%02x", $0) }.joined()
    }
}

public enum KeepsSettings {
    public static let baseURLKey = "ios.sync.base_url"
    public static let libraryIDKey = "ios.sync.library_id"
    private static let cloudLibraryIDKey = "ios.sync.cloud_library_id"
    private static let legacyCredentialKey = "ios.sync.access_credential"
    private static let account = "access-credential"

    public static func load(defaults: UserDefaults = .standard) throws -> KeepsConfiguration? {
        try load(defaults: defaults, credentials: KeepsKeychain())
    }

    static func load(defaults: UserDefaults, credentials: any KeepsCredentialStore) throws -> KeepsConfiguration? {
        let base = (defaults.string(forKey: baseURLKey) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        guard !base.isEmpty else { return nil }
        let library = defaults.string(forKey: libraryIDKey) ?? "local-library"
        let url = try validate(base, library: library)
        if let id = defaults.string(forKey: cloudLibraryIDKey) {
            return KeepsConfiguration(baseURL: url, libraryID: library, cloudLibraryID: id)
        }
        var credential: String?
        if let data = try credentials.read(account) {
            guard let value = String(data: data, encoding: .utf8) else { throw KeepsAPIError.invalidResponse }
            credential = value
        } else if let legacy = defaults.string(forKey: legacyCredentialKey), !legacy.isEmpty {
            try credentials.write(Data(legacy.utf8), for: account)
            credential = legacy
        }
        if credential != nil { defaults.removeObject(forKey: legacyCredentialKey) }
        return KeepsConfiguration(baseURL: url, libraryID: library, accessCredential: credential)
    }

    public static func save(_ configuration: KeepsConfiguration) throws {
        try save(configuration, defaults: .standard, credentials: KeepsKeychain(),
                 root: URL.applicationSupportDirectory.appendingPathComponent("Keeps"))
    }

    static func save(_ configuration: KeepsConfiguration, defaults: UserDefaults, credentials: any KeepsCredentialStore, root: URL) throws {
        let base = configuration.baseURL.absoluteString
        let library = configuration.libraryID
        _ = try validate(base, library: library)
        if let id = configuration.cloudLibraryID {
            guard !id.isEmpty else { throw KeepsAPIError.invalidConfiguration }
            if defaults.string(forKey: cloudLibraryIDKey) == nil,
               let previous = try load(defaults: defaults, credentials: credentials),
               previous.libraryID == library, origin(previous.baseURL) == origin(configuration.baseURL),
               previous.cacheIdentity != id {
                try migrate(previous, to: configuration, root: root, credentials: credentials)
            } else {
                try credentials.write(nil, for: account)
            }
            defaults.set(id, forKey: cloudLibraryIDKey)
        } else {
            let value = configuration.accessCredential ?? ""
            try credentials.write(value.isEmpty ? nil : Data(value.utf8), for: account)
            defaults.removeObject(forKey: cloudLibraryIDKey)
        }
        defaults.set(base, forKey: baseURLKey)
        defaults.set(library, forKey: libraryIDKey)
        defaults.removeObject(forKey: legacyCredentialKey)
    }

    private static func migrate(_ old: KeepsConfiguration, to new: KeepsConfiguration, root: URL, credentials: any KeepsCredentialStore) throws {
        let files = FileManager.default
        let catalogs = root.appendingPathComponent("Catalogs")
        let folders = [("OfflineRebuild", old.offlineRebuildKey, new.offlineRebuildKey),
                       ("AICulling", old.aiCullingKey, new.aiCullingKey)]
        for path in [root, catalogs] + folders.map({ root.appendingPathComponent($0.0) }) where files.fileExists(atPath: path.path) {
            if try path.resourceValues(forKeys: [.isSymbolicLinkKey]).isSymbolicLink == true {
                throw CocoaError(.fileWriteNoPermission)
            }
        }
        var moved: [(URL, URL)] = []
        var catalogMoved = false
        do {
            for (name, source, target) in folders {
                let parent = root.appendingPathComponent(name)
                let from = parent.appendingPathComponent(source)
                let to = parent.appendingPathComponent(target)
                if files.fileExists(atPath: from.path), !files.fileExists(atPath: to.path) {
                    try files.moveItem(at: from, to: to)
                    moved.append((from, to))
                }
            }
            catalogMoved = try KeepsLibraryDatabase.migrate(from: old, to: new, root: catalogs)
            try credentials.write(nil, for: account)
        } catch {
            if catalogMoved { _ = try KeepsLibraryDatabase.migrate(from: new, to: old, root: catalogs) }
            for (from, to) in moved.reversed() { try files.moveItem(at: to, to: from) }
            throw error
        }
    }

    private static func origin(_ url: URL) -> [String] {
        let scheme = url.scheme?.lowercased() ?? ""
        let port = url.port ?? (scheme == "https" ? 443 : 80)
        return [scheme, url.host?.lowercased() ?? "", String(port), url.path.trimmingCharacters(in: CharacterSet(charactersIn: "/"))]
    }

    private static func validate(_ base: String, library: String) throws -> URL {
        guard let url = URL(string: base), ["http", "https"].contains(url.scheme?.lowercased() ?? ""), url.host != nil,
              url.user == nil, url.password == nil, url.query == nil, url.fragment == nil, !library.isEmpty else { throw KeepsAPIError.invalidConfiguration }
        return url
    }
}

protocol KeepsCredentialStore: Sendable {
    func read(_ account: String) throws -> Data?
    func write(_ data: Data?, for account: String) throws
}

struct KeepsKeychain: KeepsCredentialStore {
    private func query(_ account: String) -> [String: Any] {
        [kSecClass as String: kSecClassGenericPassword, kSecAttrService as String: "local.keeps.nas", kSecAttrAccount as String: account]
    }

    func read(_ account: String) throws -> Data? {
        var request = query(account)
        request[kSecReturnData as String] = true
        request[kSecMatchLimit as String] = kSecMatchLimitOne
        var item: CFTypeRef?
        let status = SecItemCopyMatching(request as CFDictionary, &item)
        if status == errSecItemNotFound { return nil }
        guard status == errSecSuccess else { throw keychainError(status) }
        guard let data = item as? Data else { throw KeepsAPIError.invalidResponse }
        return data
    }

    func write(_ data: Data?, for account: String) throws {
        let query = query(account)
        guard let data else {
            let status = SecItemDelete(query as CFDictionary)
            guard status == errSecSuccess || status == errSecItemNotFound else { throw keychainError(status) }
            return
        }
        let changes: [String: Any] = [kSecValueData as String: data,
                                     kSecAttrAccessible as String: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly]
        let status = SecItemUpdate(query as CFDictionary, changes as CFDictionary)
        if status == errSecItemNotFound {
            let item = query.merging(changes) { _, new in new }
            let added = SecItemAdd(item as CFDictionary, nil)
            guard added == errSecSuccess else { throw keychainError(added) }
        } else if status != errSecSuccess { throw keychainError(status) }
    }

    private func keychainError(_ status: OSStatus) -> NSError {
        NSError(domain: NSOSStatusErrorDomain, code: Int(status), userInfo: [NSLocalizedDescriptionKey: SecCopyErrorMessageString(status, nil) as String? ?? "Keychain error \(status)"])
    }
}
