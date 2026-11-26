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

    func sync() -> AsyncThrowingStream<SyncProgress, Error> { play(syncScript, error: syncError) }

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
}
