import Foundation
import MataUI
import Observation

/// Runs a sync and turns "the server requires a full sync" into an explicit user choice,
/// as Anki does: picking the wrong direction discards one side's changes.
@MainActor
@Observable
final class SyncCoordinator {
    enum Phase: Equatable {
        case idle
        case running(SyncProgress)
        case needsFullSyncChoice
        case done(SyncOutcome)
        case failed(String)
    }

    private(set) var phase: Phase = .idle
    private let client: any MataCoreClient
    private let onFinished: @MainActor () async -> Void

    init(client: any MataCoreClient, onFinished: @escaping @MainActor () async -> Void = {}) {
        self.client = client
        self.onFinished = onFinished
    }

    var isRunning: Bool {
        if case .running = phase { return true }
        return false
    }

    var statusText: String? {
        switch phase {
        case .idle: nil
        case .running(.connecting): "Connecting…"
        case .running(.collection(let sent, let received)): "Syncing collection (\(sent)↑ \(received)↓)"
        case .running(.media(let done, let total)): total > 0 ? "Syncing media \(done)/\(total)" : "Syncing media…"
        case .running(.finished): "Finishing…"
        case .needsFullSyncChoice: "Full sync required"
        case .done(.noChanges): "Already up to date"
        case .done(.synced): "Synced"
        case .done(.fullSyncRequired): "Full sync required"
        case .failed(let message): "Sync failed: \(message)"
        }
    }

    func sync() async {
        await run(client.sync())
    }

    func fullSync(_ direction: FullSyncDirection) async {
        guard phase == .needsFullSyncChoice else { return }
        await run(client.fullSync(direction))
    }

    func cancelFullSyncChoice() {
        if phase == .needsFullSyncChoice { phase = .idle }
    }

    private func run(_ stream: AsyncThrowingStream<SyncProgress, Error>) async {
        guard !isRunning else { return }
        phase = .running(.connecting)
        do {
            for try await progress in stream {
                switch progress {
                case .finished(.fullSyncRequired):
                    phase = .needsFullSyncChoice
                case .finished(let outcome):
                    phase = .done(outcome)
                default:
                    phase = .running(progress)
                }
            }
            if isRunning {
                // A stream that ends without `.finished` is a protocol bug, not success.
                phase = .failed("sync ended without a result")
            }
        } catch {
            phase = .failed(Self.describe(error))
        }
        await onFinished()
    }

    static func describe(_ error: Error) -> String {
        switch error as? MataCoreError {
        case .sync(let message), .storage(let message), .notFound(let message), .invalidInput(let message):
            message
        default:
            String(describing: error)
        }
    }
}
