import Foundation
import Observation

/// The sync server's backup of this account as the apps show it, and the one question it
/// can ask: whether a snapshot the server held back may replace the backup.
///
/// Only Mata sync servers have backups; on any other server `status` stays `nil` and
/// nothing shows. A snapshot raises `onReviewNeeded` once per device (remembered in
/// `defaults`), so a notification is not repeated on every sync while it waits.
@MainActor
@Observable
public final class BackupModel {
    public private(set) var status: BackupStatus?
    /// Why the last refresh or decision failed; cleared by the next success.
    public private(set) var problem: String?
    public private(set) var isResolving = false
    /// Set when a decision arrived for a snapshot no longer waiting; the status shown is
    /// the fresh one.
    public private(set) var supersededNotice = false

    @ObservationIgnored private let defaults: UserDefaults
    @ObservationIgnored public var onReviewNeeded: ((BlockedBackup) -> Void)?

    nonisolated static let notifiedKey = "backup.notifiedSnapshot"

    public init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
    }

    public var needsReview: BlockedBackup? { status?.needsReview }

    public func refresh(_ client: any MataCoreClient) async {
        do {
            apply(try await client.backupStatus())
            problem = nil
        } catch {
            // Keep the last status: a failed check says nothing about the backup.
            problem = Self.describe(error)
        }
    }

    public func resolve(_ resolution: BackupResolution, client: any MataCoreClient) async {
        guard let blocked = needsReview, !isResolving else { return }
        isResolving = true
        defer { isResolving = false }
        supersededNotice = false
        do {
            switch try await client.resolveBackup(snapshotID: blocked.snapshotID, resolution: resolution) {
            case .accepted(let status):
                apply(status)
                problem = nil
            case .superseded:
                supersededNotice = true
                await refresh(client)
            }
        } catch {
            problem = Self.describe(error)
        }
    }

    /// On logout or a change of account: the backup shown was the old account's.
    public func reset() {
        status = nil
        problem = nil
        supersededNotice = false
    }

    private func apply(_ status: BackupStatus?) {
        self.status = status
        guard let blocked = status?.needsReview,
              defaults.string(forKey: Self.notifiedKey) != blocked.snapshotID
        else { return }
        defaults.set(blocked.snapshotID, forKey: Self.notifiedKey)
        onReviewNeeded?(blocked)
    }

    static func describe(_ error: Error) -> String {
        switch error as? MataCoreError {
        case .sync(let message), .storage(let message), .notFound(let message), .invalidInput(let message):
            message
        case .boundExceeded(let name, let limit):
            "\(name) exceeds \(limit)"
        case .nothingToUndo:
            "Nothing to undo"
        case nil:
            error.localizedDescription
        }
    }
}
