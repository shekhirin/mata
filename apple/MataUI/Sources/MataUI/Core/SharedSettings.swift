import Foundation
import os

private let log = Logger(subsystem: "com.shekhirin.mata", category: "shared-settings")

/// Whether settings and the sync host key follow the user to their other devices.
/// iCloud needs the build's iCloud entitlements, which ad-hoc signed builds cannot carry.
public enum SharingScope: Sendable, Hashable {
    case iCloud
    case thisDevice

    /// Info.plist key the apps set from the same build configuration that picks the
    /// iCloud entitlements, so the two can never disagree.
    public static let infoPlistKey = "MataSharesThroughICloud"

    public static func ofBuild(_ bundle: Bundle = .main) -> SharingScope {
        bundle.object(forInfoDictionaryKey: infoPlistKey) as? String == "YES" ? .iCloud : .thisDevice
    }
}

/// A key-value store of settings that follow the user: `NSUbiquitousKeyValueStore` with
/// iCloud, a `UserDefaults` suite otherwise.
public protocol SettingsStore: AnyObject {
    func object(forKey key: String) -> Any?
    func set(_ value: Any?, forKey key: String)
    func storedKeys() -> [String]
    @discardableResult func synchronize() -> Bool
}

extension NSUbiquitousKeyValueStore: SettingsStore {
    public func storedKeys() -> [String] { Array(dictionaryRepresentation.keys) }
}

extension UserDefaults: SettingsStore {
    public func storedKeys() -> [String] { Array(dictionaryRepresentation().keys) }
}

/// One setting that follows the user. Device-specific state (AnkiConnect, media sync,
/// sync cursors, RWKV states, undo) is deliberately absent.
public enum SharedSetting: Hashable, Sendable {
    case theme
    case answerButtons
    /// The native vocab card toggles (`VocabDisplayOptions`, one JSON string).
    case vocabDisplay
    /// Where "Find Audio" looks (`WordAudioSources`, one JSON string).
    case wordAudioSources
    case syncAccount
    /// Whether a notetype shows its own HTML. One key per notetype so two devices
    /// changing different notetypes never overwrite each other.
    case notetypeHTML(NotetypeID)

    /// Settings the apps keep under the same `UserDefaults` key and raw values.
    public static let preferences: [SharedSetting] = [.theme, .answerButtons, .vocabDisplay, .wordAudioSources]

    private static let notetypePrefix = "notetype."
    private static let htmlSuffix = ".html"

    public var key: String {
        switch self {
        case .theme: "theme"
        case .answerButtons: "answerButtons"
        case .vocabDisplay: "vocabDisplay"
        case .wordAudioSources: WordAudioSources.key
        case .syncAccount: "syncAccount"
        case .notetypeHTML(let id): "\(Self.notetypePrefix)\(id)\(Self.htmlSuffix)"
        }
    }

    public init?(key: String) {
        if let setting = (Self.preferences + [.syncAccount]).first(where: { $0.key == key }) {
            self = setting
        } else if key.hasPrefix(Self.notetypePrefix), key.hasSuffix(Self.htmlSuffix),
                  let id = NotetypeID(key.dropFirst(Self.notetypePrefix.count).dropLast(Self.htmlSuffix.count)) {
            self = .notetypeHTML(id)
        } else {
            return nil
        }
    }

    /// Whether `raw` is a value this build understands; a newer build's value is left
    /// alone rather than adopted as garbage.
    fileprivate func accepts(_ raw: String) -> Bool {
        switch self {
        case .theme: Appearance(rawValue: raw) != nil
        case .answerButtons: AnswerButtons(rawValue: raw) != nil
        case .vocabDisplay: VocabDisplayOptions(rawValue: raw) != nil
        case .wordAudioSources: WordAudioSources(rawValue: raw) != nil
        case .syncAccount, .notetypeHTML: false
        }
    }
}

public struct SyncAccount: Codable, Hashable, Sendable {
    public var endpoint: URL
    public var username: String

    public init(endpoint: URL, username: String) {
        self.endpoint = endpoint
        self.username = username
    }
}

/// Signing out is stored rather than the key removed, so a device that has not heard of
/// the sign-out yet cannot mistake "absent" for "never set" and publish its own account.
public enum SyncAccountState: Codable, Hashable, Sendable {
    case signedIn(SyncAccount)
    case signedOut
}

/// Settings shared across the user's devices. Local storage (`UserDefaults`, the sidecar)
/// stays what the apps read; this mirrors it to `store` and reports other devices'
/// changes. The store's own last-writer-wins per key resolves concurrent edits.
@MainActor
public final class SharedSettings {
    public typealias ChangeHandler = @MainActor (Set<SharedSetting>) -> Void

    public enum Failure: Error, Equatable, CustomStringConvertible {
        case unreadableSyncAccount

        public var description: String {
            switch self {
            case .unreadableSyncAccount: "The shared sync account could not be read."
            }
        }
    }

    public let scope: SharingScope
    /// Why the store stopped accepting writes (iCloud's key-value quota), if it did.
    public private(set) var problem: String?
    private let store: any SettingsStore
    private var handler: ChangeHandler?
    private var mirrored: UserDefaults?
    private var observers: [any NSObjectProtocol] = []

    public init(store: any SettingsStore, scope: SharingScope) {
        self.store = store
        self.scope = scope
    }

    /// Delivers other devices' changes to `handler` from now on, and asks the store to
    /// catch up with iCloud.
    public func start(onChange handler: @escaping ChangeHandler) {
        self.handler = handler
        observers.append(NotificationCenter.default.addObserver(
            forName: NSUbiquitousKeyValueStore.didChangeExternallyNotification, object: store, queue: .main
        ) { [weak self] note in
            let reason = note.userInfo?[NSUbiquitousKeyValueStoreChangeReasonKey] as? Int
            let keys = note.userInfo?[NSUbiquitousKeyValueStoreChangedKeysKey] as? [String] ?? []
            MainActor.assumeIsolated { self?.storeChanged(reason: reason, keys: keys) }
        })
        store.synchronize()
    }

    private func storeChanged(reason: Int?, keys: [String]) {
        if reason == NSUbiquitousKeyValueStoreQuotaViolationChange {
            problem = "iCloud's settings storage is full; changes stay on this device."
            log.error("iCloud key-value quota exceeded")
            return
        }
        var changed = Set(keys.compactMap(SharedSetting.init(key:)))
        if let defaults = mirrored {
            for setting in SharedSetting.preferences where changed.contains(setting) {
                if !adopt(setting, into: defaults) { changed.remove(setting) }
            }
        }
        if !changed.isEmpty { handler?(changed) }
    }

    // MARK: Preferences

    /// Keeps `SharedSetting.preferences` in `defaults` and the store equal: shared values
    /// win, values set only here are published, and later local writes are published as
    /// they happen. Returns the settings it changed in `defaults`.
    @discardableResult
    public func mirrorPreferences(into defaults: UserDefaults) -> Set<SharedSetting> {
        mirrored = defaults
        var adopted = Set<SharedSetting>()
        for setting in SharedSetting.preferences {
            if store.object(forKey: setting.key) == nil {
                publish(setting, from: defaults)
            } else if adopt(setting, into: defaults) {
                adopted.insert(setting)
            }
        }
        observers.append(NotificationCenter.default.addObserver(
            forName: UserDefaults.didChangeNotification, object: defaults, queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self, let defaults = self.mirrored else { return }
                for setting in SharedSetting.preferences { self.publish(setting, from: defaults) }
            }
        })
        return adopted
    }

    /// Only values the user actually chose are published: an unset default must not
    /// overwrite another device's choice.
    private func publish(_ setting: SharedSetting, from defaults: UserDefaults) {
        guard let raw = defaults.string(forKey: setting.key), setting.accepts(raw) else { return }
        put(raw, for: setting)
    }

    private func adopt(_ setting: SharedSetting, into defaults: UserDefaults) -> Bool {
        guard let raw = store.object(forKey: setting.key) as? String, setting.accepts(raw),
              defaults.string(forKey: setting.key) != raw
        else { return false }
        defaults.set(raw, forKey: setting.key)
        return true
    }

    // MARK: Sync account

    public func syncAccount() throws -> SyncAccountState? {
        guard let object = store.object(forKey: SharedSetting.syncAccount.key) else { return nil }
        guard let data = object as? Data,
              let state = try? JSONDecoder().decode(SyncAccountState.self, from: data)
        else { throw Failure.unreadableSyncAccount }
        return state
    }

    public func setSyncAccount(_ state: SyncAccountState) throws {
        let encoder = JSONEncoder()
        // Stable bytes, so re-publishing an unchanged account is a no-op.
        encoder.outputFormatting = .sortedKeys
        put(try encoder.encode(state), for: .syncAccount)
    }

    // MARK: Notetype rendering

    /// Every notetype's shared HTML choice.
    public var notetypeHTML: [NotetypeID: Bool] {
        var choices: [NotetypeID: Bool] = [:]
        for key in store.storedKeys() {
            guard case .notetypeHTML(let id)? = SharedSetting(key: key),
                  let html = store.object(forKey: key) as? Bool
            else { continue }
            choices[id] = html
        }
        return choices
    }

    public func setNotetypeHTML(_ html: Bool, for notetypeID: NotetypeID) {
        put(html, for: .notetypeHTML(notetypeID))
    }

    /// Writes only real changes, so echoes of adopted values do not churn iCloud.
    private func put<Value: Equatable>(_ value: Value, for setting: SharedSetting) {
        guard store.object(forKey: setting.key) as? Value != value else { return }
        store.set(value, forKey: setting.key)
    }
}
