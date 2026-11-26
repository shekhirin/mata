import Foundation
import MataCore

/// GUI actions browser extensions ask for (`guiBrowse`, `guiAddCards`).
enum AnkiConnectGuiRequest: Sendable, Hashable {
    case browse(query: String, cardIDs: [Int64])
    case addCards(noteID: Int64?)
}

/// Receives AnkiConnect GUI callbacks on the collection worker thread and forwards them;
/// the handler is responsible for hopping to the main actor.
final class AnkiConnectGuiBridge: AnkiConnectGuiCallbacks {
    private let handler: @Sendable (AnkiConnectGuiRequest) -> Void

    init(handler: @escaping @Sendable (AnkiConnectGuiRequest) -> Void) {
        self.handler = handler
    }

    func guiBrowse(query: String, cardIds: [Int64]) {
        handler(.browse(query: query, cardIDs: cardIds))
    }

    func guiAddCards(noteId: Int64?) {
        handler(.addCards(noteID: noteId))
    }
}

/// Lifecycle of the embedded AnkiConnect server. Each state carries only what it owns.
enum AnkiConnectStatus: Sendable, Hashable {
    case disabled
    case running(address: String)
    case failed(String)

    var summary: String {
        switch self {
        case .disabled: "AnkiConnect off"
        case .running(let address): "AnkiConnect on \(address)"
        case .failed(let message): "AnkiConnect failed: \(message)"
        }
    }
}

/// Owns the embedded AnkiConnect HTTP server. Requests are served by the collection's own
/// worker in Rust, so Yomitan writes and in-app edits are serialized there.
@MainActor
final class AnkiConnectService {
    private let collection: MataCollection
    private let bridge: AnkiConnectGuiBridge
    private var server: AnkiConnectServer?
    private(set) var status: AnkiConnectStatus = .disabled

    init(collection: MataCollection, onGuiRequest: @escaping @Sendable (AnkiConnectGuiRequest) -> Void) {
        self.collection = collection
        self.bridge = AnkiConnectGuiBridge(handler: onGuiRequest)
    }

    /// Applies `configuration`, restarting the server when it is already running so a
    /// port or origin change takes effect immediately.
    func apply(_ configuration: AnkiConnectConfiguration) async -> AnkiConnectStatus {
        await stop()
        guard configuration.enabled else {
            status = .disabled
            return status
        }
        if let problem = configuration.validate() {
            status = .failed(problem.description)
            return status
        }
        return start(bindAddress: configuration.bindAddress, allowedOrigins: configuration.allowedOrigins)
    }

    /// Starts on `bindAddress` as given; `127.0.0.1:0` picks a free port (tests).
    func start(bindAddress: String, allowedOrigins: [String]) -> AnkiConnectStatus {
        do {
            let started = try collection.startAnkiConnect(
                settings: AnkiConnectSettings(bindAddress: bindAddress, apiKey: nil, allowedOrigins: allowedOrigins),
                gui: bridge
            )
            server = started
            status = .running(address: started.boundAddress())
        } catch {
            status = .failed(String(describing: error))
        }
        return status
    }

    func stop() async {
        guard let running = server else { return }
        server = nil
        try? await running.stop()
        status = .disabled
    }
}
