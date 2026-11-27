import Foundation
import MataUI

/// User preferences persisted in `UserDefaults`. Theme, scheduler and answer buttons are
/// mirrored to the user's other devices by `SharedSettings`; the sync account and its host
/// key live there and in `KeychainStore`.
@MainActor
@Observable
final class Preferences {
    /// Also where `SharedSettings` mirrors theme, scheduler and answer buttons.
    let defaults: UserDefaults

    var theme: Appearance { didSet { defaults.set(theme.rawValue, forKey: Key.theme) } }
    var scheduler: SchedulingMode { didSet { defaults.set(scheduler.rawValue, forKey: Key.scheduler) } }
    var answerButtons: AnswerButtons { didSet { defaults.set(answerButtons.rawValue, forKey: Key.answerButtons) } }
    var syncMedia: Bool { didSet { defaults.set(syncMedia, forKey: Key.syncMedia) } }
    var ankiConnectEnabled: Bool { didSet { defaults.set(ankiConnectEnabled, forKey: Key.ankiConnectEnabled) } }
    var ankiConnectPort: Int { didSet { defaults.set(ankiConnectPort, forKey: Key.ankiConnectPort) } }
    var ankiConnectAllowedOrigins: [String] {
        didSet { defaults.set(ankiConnectAllowedOrigins, forKey: Key.ankiConnectAllowedOrigins) }
    }

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
        theme = defaults.string(forKey: Key.theme).flatMap(Appearance.init(rawValue:)) ?? .system
        scheduler = defaults.string(forKey: Key.scheduler).flatMap(SchedulingMode.init(rawValue:)) ?? .rwkvInstant
        answerButtons = defaults.string(forKey: Key.answerButtons).flatMap(AnswerButtons.init(rawValue:)) ?? .two
        syncMedia = defaults.object(forKey: Key.syncMedia) as? Bool ?? true
        ankiConnectEnabled = defaults.object(forKey: Key.ankiConnectEnabled) as? Bool ?? true
        ankiConnectPort = defaults.object(forKey: Key.ankiConnectPort) as? Int ?? AnkiConnectConfiguration.defaultPort
        ankiConnectAllowedOrigins = defaults.stringArray(forKey: Key.ankiConnectAllowedOrigins) ?? []
    }

    /// Re-reads what `SharedSettings` adopted from another device into `defaults`.
    func reloadShared() {
        let theme = defaults.string(forKey: Key.theme).flatMap(Appearance.init(rawValue:)) ?? .system
        let scheduler = defaults.string(forKey: Key.scheduler).flatMap(SchedulingMode.init(rawValue:)) ?? .rwkvInstant
        let answerButtons = defaults.string(forKey: Key.answerButtons).flatMap(AnswerButtons.init(rawValue:)) ?? .two
        // Assign only changes: each write re-publishes through the mirror.
        if theme != self.theme { self.theme = theme }
        if scheduler != self.scheduler { self.scheduler = scheduler }
        if answerButtons != self.answerButtons { self.answerButtons = answerButtons }
    }

    /// Where the sync account lived before it was shared (`SharedSettings.syncAccount`).
    func dropLegacySyncAccount() {
        defaults.removeObject(forKey: "sync.endpoint")
        defaults.removeObject(forKey: "sync.username")
    }

    var ankiConnect: AnkiConnectConfiguration {
        AnkiConnectConfiguration(
            enabled: ankiConnectEnabled,
            port: ankiConnectPort,
            allowedOrigins: ankiConnectAllowedOrigins
        )
    }

    private enum Key {
        static let theme = "theme"
        static let scheduler = "scheduler"
        static let answerButtons = "answerButtons"
        static let syncMedia = "sync.media"
        static let ankiConnectEnabled = "ankiConnect.enabled"
        static let ankiConnectPort = "ankiConnect.port"
        static let ankiConnectAllowedOrigins = "ankiConnect.allowedOrigins"
    }
}

/// What the embedded AnkiConnect server should look like. Validation lives here so the
/// settings UI and the server controller agree on what is acceptable.
struct AnkiConnectConfiguration: Sendable, Hashable {
    /// The port Yomitan, ASBPlayer and other extensions probe by default.
    static let defaultPort = 8765

    var enabled: Bool
    var port: Int
    var allowedOrigins: [String]

    /// Loopback only: AnkiConnect has no authentication by default, so binding a public
    /// interface would expose the collection to the network.
    var bindAddress: String { "127.0.0.1:\(port)" }

    enum Problem: Error, Equatable, CustomStringConvertible {
        case portOutOfRange(Int)
        case malformedOrigin(String)

        var description: String {
            switch self {
            case .portOutOfRange(let port): "Port \(port) is outside 1–65535."
            case .malformedOrigin(let origin): "“\(origin)” is not an origin (scheme://host[:port])."
            }
        }
    }

    func validate() -> Problem? {
        guard (1...65_535).contains(port) else { return .portOutOfRange(port) }
        for origin in allowedOrigins where !Self.isOrigin(origin) {
            return .malformedOrigin(origin)
        }
        return nil
    }

    /// Parses the settings text field: one origin per line, blank lines ignored.
    static func parseOrigins(_ text: String) -> [String] {
        text.split(whereSeparator: \.isNewline)
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty }
    }

    /// Browser origins are `scheme://host[:port]` with no path; extension origins look like
    /// `chrome-extension://<id>` or `moz-extension://<uuid>`.
    static func isOrigin(_ text: String) -> Bool {
        guard let components = URLComponents(string: text),
              let scheme = components.scheme, !scheme.isEmpty,
              let host = components.host, !host.isEmpty
        else { return false }
        return components.path.isEmpty && components.query == nil && components.fragment == nil
    }
}
