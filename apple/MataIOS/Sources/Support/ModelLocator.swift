import Foundation

/// Where the bundled RWKV model is; injectable so tests can point at a missing directory.
struct ModelLocator: Sendable {
    var root: URL?

    static let bundled = ModelLocator(root: Bundle.main.url(forResource: "RWKVModels", withExtension: nil))

    /// The anki-rwkv export RWKV-Instant runs on (instant-only).
    static let instantModel = "sm98"

    func bundle(named name: String) -> URL? {
        guard let dir = root?.appending(path: name, directoryHint: .isDirectory),
              FileManager.default.fileExists(atPath: dir.appending(path: "manifest.json").path(percentEncoded: false))
        else { return nil }
        return dir
    }
}
