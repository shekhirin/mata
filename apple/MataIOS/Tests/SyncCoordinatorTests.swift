import Foundation
import MataUI
import Testing
@testable import Mata

/// Plays back fixed sync scripts; every non-sync call is unused by `SyncCoordinator`.
final class ScriptedSyncClient: MataCoreClient, @unchecked Sendable {
    // Written before the coordinator runs and only read afterwards.
    var syncScript: [SyncProgress] = []
    var fullSyncScript: [SyncProgress] = []
    var syncError: MataCoreError?
    private(set) var fullSyncDirections: [FullSyncDirection] = []
    private(set) var syncCount = 0

    func sync() -> AsyncThrowingStream<SyncProgress, Error> {
        syncCount += 1
        return play(syncScript, error: syncError)
    }

    func fullSync(_ direction: FullSyncDirection) -> AsyncThrowingStream<SyncProgress, Error> {
        fullSyncDirections.append(direction)
        return play(fullSyncScript, error: nil)
    }

    private func play(_ steps: [SyncProgress], error: MataCoreError?) -> AsyncThrowingStream<SyncProgress, Error> {
        AsyncThrowingStream { continuation in
            for step in steps { continuation.yield(step) }
            continuation.finish(throwing: error)
        }
    }

    func decks() async throws -> [DeckSummary] { [] }
    func createDeck(named name: String) async throws -> DeckSummary { throw MataCoreError.invalidInput("unused") }
    func notetypes() async throws -> [Notetype] { [] }
    func nextCard(in deckID: DeckID) async throws -> StudyCard? { nil }
    func answer(card cardID: CardID, rating: Rating, timeTakenMs: Int64) async throws -> AnswerOutcome { throw MataCoreError.invalidInput("unused") }
    func undoLastReview() async throws -> UndoOutcome { throw MataCoreError.nothingToUndo }
    func findCards(query: String) async throws -> [CardID] { [] }
    func browserRows(for cardIDs: [CardID]) async throws -> [BrowserRow] { [] }
    func note(id: NoteID) async throws -> Note { throw MataCoreError.notFound("unused") }
    func updateNoteFields(noteID: NoteID, fields: [String: String]) async throws {}
    func addTags(noteIDs: [NoteID], tags: [String]) async throws {}
    func removeTags(noteIDs: [NoteID], tags: [String]) async throws {}
    func mediaData(named filename: String) async throws -> Data? { nil }
}

/// Stands in for UIKit's background task grants: the first `expiringGrants` grants expire
/// as soon as they begin, as when the user leaves the app right after tapping Sync.
@MainActor
final class FakeBackground {
    var expiringGrants = 0
    var active = false
    private(set) var begun = 0
    private(set) var released = 0

    var execution: BackgroundExecution {
        BackgroundExecution(
            begin: { [self] _, onExpiry in
                begun += 1
                if expiringGrants > 0 {
                    expiringGrants -= 1
                    onExpiry()
                }
                return { [self] in released += 1 }
            },
            isActive: { [self] in active }
        )
    }
}

@MainActor
@Suite struct SyncCoordinatorTests {
    @Test func normalSyncReportsOutcomeAndNotifies() async {
        let client = ScriptedSyncClient()
        client.syncScript = [.connecting, .collection(sentChunks: 2, receivedChunks: 1), .media(transferred: 1, total: 3), .finished(.synced)]
        var notified = 0
        let sync = SyncCoordinator(client: client) { notified += 1 }
        await sync.sync()
        #expect(sync.phase == .done(.synced))
        #expect(sync.statusText == "Synced")
        #expect(notified == 1)
    }

    @Test func fullSyncRequiredAsksAndRunsChosenDirection() async {
        let client = ScriptedSyncClient()
        client.syncScript = [.connecting, .finished(.fullSyncRequired)]
        client.fullSyncScript = [.connecting, .collection(sentChunks: 0, receivedChunks: 5), .finished(.synced)]
        let sync = SyncCoordinator(client: client)
        await sync.sync()
        #expect(sync.phase == .needsFullSyncChoice)

        await sync.fullSync(.download)
        #expect(sync.phase == .done(.synced))
        #expect(client.fullSyncDirections == [.download])

        // A full sync is only allowed as the answer to the server's demand.
        await sync.fullSync(.upload)
        #expect(client.fullSyncDirections == [.download])
    }

    @Test func cancellingTheChoiceDoesNothing() async {
        let client = ScriptedSyncClient()
        client.syncScript = [.finished(.fullSyncRequired)]
        let sync = SyncCoordinator(client: client)
        await sync.sync()
        sync.cancelFullSyncChoice()
        #expect(sync.phase == .idle)
        await sync.fullSync(.download)
        #expect(client.fullSyncDirections.isEmpty)
    }

    /// On device SwiftUI dismisses the confirmation dialog (calling the binding's setter)
    /// before the tapped button's action runs; the choice must still go through.
    @Test func choiceStillRunsWhenTheDialogIsDismissedFirst() async {
        let client = ScriptedSyncClient()
        client.syncScript = [.finished(.fullSyncRequired)]
        client.fullSyncScript = [.connecting, .finished(.synced)]
        let sync = SyncCoordinator(client: client)
        await sync.sync()
        #expect(sync.phase == .needsFullSyncChoice)

        sync.dismissFullSyncChoice()
        #expect(sync.phase == .idle)
        await sync.fullSync(.download)
        #expect(client.fullSyncDirections == [.download])
        #expect(sync.phase == .done(.synced))
    }

    @Test func errorsAndTruncatedStreamsFail() async {
        let client = ScriptedSyncClient()
        client.syncScript = [.connecting]
        client.syncError = .sync("401 unauthorized")
        let sync = SyncCoordinator(client: client)
        await sync.sync()
        #expect(sync.phase == .failed("401 unauthorized"))

        client.syncError = nil
        await sync.sync()
        #expect(sync.phase == .failed("sync ended without a result"))
    }

    @Test func suspensionPausesAndActivationResumes() async {
        let client = ScriptedSyncClient()
        client.syncScript = [.connecting]
        client.syncError = .sync("The network connection was lost.")
        let background = FakeBackground()
        background.expiringGrants = 1
        let sync = SyncCoordinator(client: client, background: background.execution)
        await sync.sync()
        #expect(sync.phase == .interrupted)
        #expect(sync.statusText == "Sync paused in background")
        #expect(background.released == background.begun)

        client.syncScript = [.connecting, .finished(.synced)]
        client.syncError = nil
        await sync.resumeIfInterrupted()
        #expect(sync.phase == .done(.synced))
        #expect(client.syncCount == 2)

        // Only an interrupted sync is resumed.
        await sync.resumeIfInterrupted()
        #expect(client.syncCount == 2)
    }

    /// The dropped request may only fail after the app is active again, past the
    /// activation that would have resumed it.
    @Test func suspensionNoticedWhileActiveResumesAtOnce() async {
        let client = ScriptedSyncClient()
        client.syncScript = [.connecting]
        client.syncError = .sync("The network connection was lost.")
        let background = FakeBackground()
        background.expiringGrants = 1
        background.active = true
        let sync = SyncCoordinator(client: client, background: background.execution)
        await sync.sync()
        // The rerun was not suspended, so its error is a real failure, and it stops there.
        #expect(sync.phase == .failed("The network connection was lost."))
        #expect(client.syncCount == 2)
        #expect(background.begun == 2)
        #expect(background.released == 2)
    }

    @Test func errorsWithoutSuspensionStillFail() async {
        let client = ScriptedSyncClient()
        client.syncScript = [.connecting]
        client.syncError = .sync("The network connection was lost.")
        let background = FakeBackground()
        let sync = SyncCoordinator(client: client, background: background.execution)
        await sync.sync()
        #expect(sync.phase == .failed("The network connection was lost."))
        await sync.resumeIfInterrupted()
        #expect(client.syncCount == 1)
    }
}
