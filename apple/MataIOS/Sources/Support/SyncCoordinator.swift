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
        /// iOS suspended the app mid-sync; it reruns, started the same way, when the app
        /// is active again.
        case interrupted(SyncTrigger)
    }

    private(set) var phase: Phase = .idle
    /// When a sync last ended with both sides in agreement; in memory only, since every
    /// launch syncs again when automatic sync is on.
    private(set) var lastSynced: Date?
    /// Whether the server's last answer asked for a full sync. Kept apart from `phase`
    /// because SwiftUI may dismiss the choice dialog (resetting what it shows) before
    /// the tapped button's action runs; only an explicit cancel or a new sync withdraws it.
    private var fullSyncOffered = false
    private let client: any MataCoreClient
    private let background: BackgroundExecution
    private let onFinished: @MainActor () async -> Void
    private let now: @MainActor () -> Date

    init(
        client: any MataCoreClient,
        background: BackgroundExecution = .foregroundOnly,
        onFinished: @escaping @MainActor () async -> Void = {},
        // Last, so a trailing closure still binds to `onFinished`.
        now: @escaping @MainActor () -> Date = { Date() }
    ) {
        self.client = client
        self.background = background
        self.now = now
        self.onFinished = onFinished
    }

    var isRunning: Bool {
        if case .running = phase { return true }
        return false
    }

    /// Media sync fraction (0…1) while files transfer with a known total, else nil.
    var mediaFraction: Double? {
        guard case .running(.media(let done, let total)) = phase, total > 0 else { return nil }
        return min(1, Double(done) / Double(total))
    }

    /// What a running sync is doing. Nil once it ends: a routine sync that worked needs no
    /// announcement, so success leaves nothing on screen.
    var progressText: String? {
        guard case .running(let progress) = phase else { return nil }
        return switch progress {
        case .connecting: "Connecting…"
        case .collection(let sent, let received): "Syncing collection (\(sent)↑ \(received)↓)"
        case .media(let done, let total): total > 0 ? "Syncing media \(done)/\(total)" : "Syncing media…"
        case .finished: "Finishing…"
        }
    }

    /// An ended sync that left the collection out of step with the server, shown until a
    /// later sync settles it. The full-sync choice has its own dialog.
    var issueText: String? {
        switch phase {
        case .failed(let message): "Sync failed: \(message)"
        case .interrupted: "Sync paused in background"
        case .done(.fullSyncRequired): "Full sync required"
        case .idle, .running, .needsFullSyncChoice, .done(.synced), .done(.noChanges): nil
        }
    }

    func sync(_ trigger: SyncTrigger = .user) async {
        guard !isRunning else { return }
        fullSyncOffered = false
        await run(client.sync(), trigger)
    }

    /// Reruns a sync that iOS cut off by suspending the app. A rerun is a normal sync even
    /// after an interrupted full sync: the server then asks for the full sync again rather
    /// than the earlier choice being applied to a collection that may have changed since.
    func resumeIfInterrupted() async {
        guard case .interrupted(let trigger) = phase else { return }
        await sync(trigger)
    }

    /// Runs the full sync the server asked for; a no-op unless it asked.
    func fullSync(_ direction: FullSyncDirection) async {
        guard fullSyncOffered, !isRunning else { return }
        fullSyncOffered = false
        await run(client.fullSync(direction), .user)
    }

    /// The dialog went away (any reason): stop showing it, keep the offer for a tap
    /// whose action SwiftUI delivers after the dismissal.
    func dismissFullSyncChoice() {
        if phase == .needsFullSyncChoice { phase = .idle }
    }

    /// The user explicitly declined.
    func cancelFullSyncChoice() {
        fullSyncOffered = false
        dismissFullSyncChoice()
    }

    private func run(_ stream: AsyncThrowingStream<SyncProgress, Error>, _ trigger: SyncTrigger) async {
        guard !isRunning else { return }
        phase = .running(.connecting)
        var suspended = false
        let lease = background.begin("Syncing", trigger) { suspended = true }
        report(to: lease)
        do {
            for try await progress in stream {
                switch progress {
                case .finished(.fullSyncRequired):
                    fullSyncOffered = true
                    phase = .needsFullSyncChoice
                case .finished(let outcome):
                    phase = .done(outcome)
                    lastSynced = now()
                default:
                    phase = .running(progress)
                    report(to: lease)
                }
            }
            if isRunning {
                // A stream that ends without `.finished` is a protocol bug, not success.
                phase = .failed("sync ended without a result")
            }
        } catch {
            // After background time expires, suspension drops the sync's sockets; the
            // resulting error says nothing about the server or the network.
            phase = suspended ? .interrupted(trigger) : .failed(Self.describe(error))
        }
        lease.end(Self.succeeded(phase))
        await onFinished()
        // The app may have come back before the dropped request surfaced as an error, so
        // the activation that would resume it has already passed.
        if phase == .interrupted(trigger), background.isActive() {
            await sync(trigger)
        }
    }

    /// Continued-processing tasks are expired when progress stalls, so every step must
    /// move the reported count. Collection chunks have no known total: each may be the
    /// last, so one more is always outstanding.
    private func report(to lease: BackgroundExecution.Lease) {
        guard case .running(let progress) = phase, let subtitle = progressText else { return }
        switch progress {
        case .connecting:
            lease.report(subtitle, 0, 1)
        case .finished:
            lease.report(subtitle, 1, 1)
        case .collection(let sent, let received):
            let chunks = Int64(sent) + Int64(received)
            lease.report(subtitle, chunks, chunks + 1)
        case .media(let done, let total):
            if total > 0 {
                lease.report(subtitle, Int64(done), Int64(total))
            } else {
                lease.report(subtitle, 0, 1)
            }
        }
    }

    private static func succeeded(_ phase: Phase) -> Bool {
        switch phase {
        case .done, .needsFullSyncChoice: true
        case .idle, .running, .failed, .interrupted: false
        }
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
