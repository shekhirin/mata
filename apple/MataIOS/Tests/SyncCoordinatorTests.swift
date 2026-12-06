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

    func serverFeatures() async throws -> ServerFeatures { ServerFeatures(studyDays: .unknown) }
    func forgetStudyDays() async throws {}
    func backupStatus() async throws -> BackupStatus? { nil }
    func resolveBackup(snapshotID: String, resolution: BackupResolution) async throws -> BackupDecision { .superseded }

    private func play(_ steps: [SyncProgress], error: MataCoreError?) -> AsyncThrowingStream<SyncProgress, Error> {
        AsyncThrowingStream { continuation in
            for step in steps { continuation.yield(step) }
            continuation.finish(throwing: error)
        }
    }

    func decks() async throws -> [DeckSummary] { [] }
    func createDeck(named name: String) async throws -> DeckSummary { throw MataCoreError.invalidInput("unused") }
    func renameDeck(_ deckID: DeckID, to name: String) async throws {}
    func moveDecks(_ deckIDs: [DeckID], under parentID: DeckID?) async throws -> Int { 0 }
    func deleteDecks(_ deckIDs: [DeckID]) async throws -> DeckDeletion { DeckDeletion(removedDecks: 0, removedCards: 0) }
    func notetypes() async throws -> [Notetype] { [] }
    func htmlNotetypes() async throws -> Set<NotetypeID> { [] }
    func setNotetypeHTML(_ notetypeID: NotetypeID, _ html: Bool) async throws {}
    func setDeckPaused(_ deckID: DeckID, _ paused: Bool) async throws {}
    func setDeckNewLimit(_ deckID: DeckID, _ limit: Int) async throws {}
    func nextCard(in scope: StudyScope) async throws -> StudyCard? { nil }
    func studyOverview(_ scope: StudyScope) async throws -> StudyOverview { StudyOverview(counts: StudyCounts(), estimatedSeconds: nil) }
    func nextDayCounts(_ scope: StudyScope) async throws -> StudyCounts { StudyCounts() }
    func answer(card cardID: CardID, rating: Rating, timeTakenMs: Int64) async throws -> AnswerOutcome { throw MataCoreError.invalidInput("unused") }
    func undoLastReview() async throws -> UndoOutcome { throw MataCoreError.nothingToUndo }
    func suspendCards(_ cardIDs: [CardID]) async throws -> Int { 0 }
    func buryCards(_ cardIDs: [CardID]) async throws -> Int { 0 }
    func restoreCards(_ cardIDs: [CardID]) async throws -> Int { 0 }
    func setFlag(_ flag: CardFlag, on cardIDs: [CardID]) async throws -> Int { 0 }
    func findCards(query: String) async throws -> [CardID] { [] }
    func browserRows(for cardIDs: [CardID]) async throws -> [BrowserRow] { [] }
    func browseCards(
        query: String,
        mode: BrowserSearchMode,
        sort: BrowserSortField,
        order: BrowserSortOrder,
        offset: Int,
        limit: Int?
    ) async throws -> BrowseResult<BrowserRow> { BrowseResult(rows: [], totalCount: 0) }
    func browseNotes(
        query: String,
        mode: BrowserSearchMode,
        sort: BrowserSortField,
        order: BrowserSortOrder,
        offset: Int,
        limit: Int?
    ) async throws -> BrowseResult<NoteBrowserRow> { BrowseResult(rows: [], totalCount: 0) }
    func note(id: NoteID) async throws -> Note { throw MataCoreError.notFound("unused") }
    func updateNoteFields(noteID: NoteID, fields: [String: String]) async throws {}
    func updateNote(noteID: NoteID, fields: [String: String], tags: [String]) async throws {}
    func deleteNotes(_ noteIDs: [NoteID]) async throws -> DeleteNotesResult { DeleteNotesResult(deletedNotes: 0, deletedCards: 0) }
    func addTags(noteIDs: [NoteID], tags: [String]) async throws {}
    func removeTags(noteIDs: [NoteID], tags: [String]) async throws {}
    func tags() async throws -> [String] { [] }
    func changeDeck(cardIDs: [CardID], to deckID: DeckID) async throws -> Int { 0 }
    func forgetCards(_ cardIDs: [CardID], restoreOriginalPosition: Bool) async throws -> Int { 0 }
    func repositionNewCards(_ cardIDs: [CardID], start: Int64, step: Int64, randomize: Bool, shift: Bool) async throws -> Int { 0 }
    func findAndReplace(
        noteIDs: [NoteID],
        fieldName: String?,
        pattern: String,
        replacement: String,
        useRegex: Bool,
        ignoreCase: Bool
    ) async throws -> FindReplaceResult { FindReplaceResult(updatedNotes: 0, replacements: 0) }
    func cardDetail(cardID: CardID) async throws -> CardDetail { throw MataCoreError.notFound("unused") }
    func renderCard(cardID: CardID) async throws -> StudyCard { throw MataCoreError.notFound("unused") }
    func canAddNote(deckID: DeckID, notetypeID: NotetypeID, fields: [String], tags: [String]) async throws -> DuplicateCheckResult {
        DuplicateCheckResult(canAdd: true)
    }
    func mediaData(named filename: String) async throws -> Data? { nil }
    func storeMedia(filename: String, data: Data) async throws {}
}

/// Stands in for UIKit's background task grants: the first `expiringGrants` grants expire
/// as soon as they begin, as when the user leaves the app right after tapping Sync.
@MainActor
final class FakeBackground {
    struct Report: Equatable {
        var subtitle: String
        var completed: Int64
        var total: Int64
    }

    var expiringGrants = 0
    var active = false
    private(set) var begun = 0
    private(set) var triggers: [SyncTrigger] = []
    private(set) var released = 0
    private(set) var reports: [Report] = []
    private(set) var results: [Bool] = []

    var execution: BackgroundExecution {
        BackgroundExecution(
            begin: { [self] _, trigger, onExpiry in
                begun += 1
                triggers.append(trigger)
                if expiringGrants > 0 {
                    expiringGrants -= 1
                    onExpiry()
                }
                return BackgroundExecution.Lease(
                    report: { [self] subtitle, completed, total in
                        reports.append(Report(subtitle: subtitle, completed: completed, total: total))
                    },
                    end: { [self] succeeded in
                        released += 1
                        results.append(succeeded)
                    }
                )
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
        let finishedAt = Date(timeIntervalSince1970: 1_800_000_000)
        let sync = SyncCoordinator(client: client, onFinished: { notified += 1 }, now: { finishedAt })
        await sync.sync()
        #expect(sync.phase == .done(.synced))
        #expect(notified == 1)
        // Success is silent: nothing stays on screen after the sync ends.
        #expect(sync.progressText == nil)
        #expect(sync.issueText == nil)
        #expect(sync.lastSynced == finishedAt)
    }

    @Test func upToDateIsAlsoSilent() async {
        let client = ScriptedSyncClient()
        client.syncScript = [.connecting, .finished(.noChanges)]
        let sync = SyncCoordinator(client: client)
        await sync.sync()
        #expect(sync.phase == .done(.noChanges))
        #expect(sync.progressText == nil)
        #expect(sync.issueText == nil)
        #expect(sync.lastSynced != nil)
    }

    @Test func failureIsAnIssueUntilALaterSyncWorks() async {
        let client = ScriptedSyncClient()
        client.syncScript = [.connecting]
        client.syncError = .sync("offline")
        let sync = SyncCoordinator(client: client)
        await sync.sync()
        #expect(sync.issueText == "Sync failed: offline")
        #expect(sync.lastSynced == nil)

        client.syncScript = [.connecting, .finished(.synced)]
        client.syncError = nil
        await sync.sync()
        #expect(sync.issueText == nil)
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
        #expect(sync.phase == .interrupted(.user))
        #expect(sync.issueText == "Sync paused in background")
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

    /// The system expires a continued-processing task whose progress stalls, so every
    /// step must advance the reported count, including open-ended collection chunks.
    @Test func everyStepReportsAdvancingProgress() async {
        let client = ScriptedSyncClient()
        client.syncScript = [
            .connecting,
            .collection(sentChunks: 1, receivedChunks: 0),
            .collection(sentChunks: 1, receivedChunks: 2),
            .media(transferred: 0, total: 0),
            .media(transferred: 2, total: 5),
            .finished(.synced),
        ]
        let background = FakeBackground()
        let sync = SyncCoordinator(client: client, background: background.execution)
        await sync.sync()
        #expect(background.reports == [
            .init(subtitle: "Connecting…", completed: 0, total: 1),
            .init(subtitle: "Connecting…", completed: 0, total: 1),
            .init(subtitle: "Syncing collection (1↑ 0↓)", completed: 1, total: 2),
            .init(subtitle: "Syncing collection (1↑ 2↓)", completed: 3, total: 4),
            .init(subtitle: "Syncing media…", completed: 0, total: 1),
            .init(subtitle: "Syncing media 2/5", completed: 2, total: 5),
        ])
        #expect(background.reports.allSatisfy { $0.total > 0 && $0.completed <= $0.total })
        #expect(background.results == [true])
    }

    /// An automatic sync must not raise the system's progress UI, also when it is rerun
    /// after suspension; a tapped Sync and the full sync it leads to may.
    @Test func triggerReachesTheGrantAndSurvivesSuspension() async {
        let client = ScriptedSyncClient()
        client.syncScript = [.connecting]
        client.syncError = .sync("The network connection was lost.")
        let background = FakeBackground()
        background.expiringGrants = 1
        let sync = SyncCoordinator(client: client, background: background.execution)
        await sync.sync(.automatic)
        #expect(sync.phase == .interrupted(.automatic))

        client.syncScript = [.connecting, .finished(.fullSyncRequired)]
        client.syncError = nil
        await sync.resumeIfInterrupted()
        client.fullSyncScript = [.connecting, .finished(.synced)]
        await sync.fullSync(.download)
        #expect(sync.phase == .done(.synced))
        #expect(background.triggers == [.automatic, .automatic, .user])
    }

    @Test func failedSyncEndsTheGrantUnsuccessfully() async {
        let client = ScriptedSyncClient()
        client.syncScript = [.connecting]
        client.syncError = .sync("401 unauthorized")
        let background = FakeBackground()
        let sync = SyncCoordinator(client: client, background: background.execution)
        await sync.sync()
        #expect(background.results == [false])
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
