import Foundation
import Security

/// Stores sync host keys, one per username. The password is never persisted: it is
/// exchanged once for a host key (`/sync/hostKey`), which is what Anki clients keep too.
/// With `.iCloud` the key travels through iCloud Keychain, so signing in on one device
/// signs in the others.
public struct KeychainStore: Sendable {
    public var service: String
    public var scope: SharingScope

    /// Shared by the iOS and macOS apps (same bundle ID, so the same keychain group).
    public static let syncService = "com.shekhirin.mata.sync"

    public init(service: String = KeychainStore.syncService, scope: SharingScope) {
        self.service = service
        self.scope = scope
    }

    public enum Failure: Error, Equatable, CustomStringConvertible {
        case status(OSStatus)

        public var description: String {
            switch self {
            case .status(let status):
                let message = SecCopyErrorMessageString(status, nil) as String? ?? "unknown error"
                return "Keychain error \(status): \(message)"
            }
        }
    }

    public func read(account: String) throws -> String? {
        var query = baseQuery(account: account)
        query[kSecReturnData as String] = true
        query[kSecMatchLimit as String] = kSecMatchLimitOne
        var item: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &item)
        switch status {
        case errSecSuccess:
            guard let data = item as? Data else { return nil }
            return String(data: data, encoding: .utf8)
        case errSecItemNotFound:
            return nil
        default:
            throw Failure.status(status)
        }
    }

    public func write(_ value: String, account: String) throws {
        let data = Data(value.utf8)
        let status = SecItemUpdate(
            baseQuery(account: account) as CFDictionary, [kSecValueData as String: data] as CFDictionary
        )
        switch status {
        case errSecSuccess:
            return
        case errSecItemNotFound:
            var add = baseQuery(account: account)
            add[kSecValueData as String] = data
            // Sync runs only while the app is open; synced items cannot be device-only.
            add[kSecAttrAccessible as String] = switch scope {
            case .iCloud: kSecAttrAccessibleWhenUnlocked
            case .thisDevice: kSecAttrAccessibleWhenUnlockedThisDeviceOnly
            }
            let addStatus = SecItemAdd(add as CFDictionary, nil)
            guard addStatus == errSecSuccess else { throw Failure.status(addStatus) }
        default:
            throw Failure.status(status)
        }
    }

    public func delete(account: String) throws {
        try delete(baseQuery(account: account))
    }

    /// Removes every key under `service` in this scope.
    public func deleteAll() throws {
        var query = baseQuery(account: nil)
        query.removeValue(forKey: kSecAttrAccount as String)
        try delete(query)
    }

    private func delete(_ query: [String: Any]) throws {
        let status = SecItemDelete(query as CFDictionary)
        guard status == errSecSuccess || status == errSecItemNotFound else { throw Failure.status(status) }
    }

    private func baseQuery(account: String?) -> [String: Any] {
        var query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
        ]
        if let account { query[kSecAttrAccount as String] = account }
        switch scope {
        case .iCloud:
            query[kSecAttrSynchronizable as String] = true
            // macOS syncs only items in the data protection keychain (iOS has no other).
            query[kSecUseDataProtectionKeychain as String] = true
        case .thisDevice:
            // Ad-hoc signed macOS builds may only use the file-based keychain.
            query[kSecAttrSynchronizable as String] = false
        }
        return query
    }
}
