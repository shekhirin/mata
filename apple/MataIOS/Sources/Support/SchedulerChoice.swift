import Foundation
import MataCore

/// The user's scheduler preference and which bundled model each RWKV mode needs.
enum SchedulerChoice: String, CaseIterable, Identifiable, Sendable {
    case rwkvInstant
    case rwkvCurve
    case fsrs

    var id: String { rawValue }

    var title: String {
        switch self {
        case .rwkvInstant: "RWKV-Instant"
        case .rwkvCurve: "RWKV-Curve"
        case .fsrs: "FSRS"
        }
    }

    var summary: String {
        switch self {
        case .rwkvInstant: "Always shows the card you are most likely to forget now."
        case .rwkvCurve: "Calendar due dates from the model's forgetting curve."
        case .fsrs: "Anki's FSRS-5 scheduler; no model needed."
        }
    }

    /// Bundled anki-rwkv export used by this mode. SM98 is instant-only; RWKV-Curve
    /// needs SM92's curve head.
    var modelName: String? {
        switch self {
        case .rwkvInstant: "sm98"
        case .rwkvCurve: "sm92"
        case .fsrs: nil
        }
    }

    var kind: SchedulerKind {
        switch self {
        case .rwkvInstant: .rwkvInstant
        case .rwkvCurve: .rwkvCurve
        case .fsrs: .fsrs
        }
    }

    static let defaultsKey = "scheduler"

    static func stored(in defaults: UserDefaults) -> SchedulerChoice {
        defaults.string(forKey: defaultsKey).flatMap(SchedulerChoice.init(rawValue:)) ?? .rwkvInstant
    }

    func store(in defaults: UserDefaults) {
        defaults.set(rawValue, forKey: Self.defaultsKey)
    }
}

/// Where the RWKV models are; injectable so tests can point at a missing directory.
struct ModelLocator: Sendable {
    var root: URL?

    static let bundled = ModelLocator(root: Bundle.main.url(forResource: "RWKVModels", withExtension: nil))

    func bundle(named name: String) -> URL? {
        guard let dir = root?.appending(path: name, directoryHint: .isDirectory),
              FileManager.default.fileExists(atPath: dir.appending(path: "manifest.json").path(percentEncoded: false))
        else { return nil }
        return dir
    }
}
