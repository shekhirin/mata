import Foundation
import SwiftUI
import Testing
@testable import MataUI

@MainActor
@Suite struct StudySessionTests {
    func makeClient() -> FakeMataCoreClient {
        FakeMataCoreClient(
            decks: [DeckSummary(id: 1, name: "Default", newCount: 2, learnCount: 0, reviewCount: 0)],
            notetypes: [Fixtures.basic],
            cards: [
                Fixtures.card(Fixtures.basic, ["猫", "cat"], id: 1),
                Fixtures.card(Fixtures.basic, ["犬", "dog"], id: 2),
            ]
        )
    }

    @Test func reviewsJoiningAfterAnAnswerAreReported() async {
        let client = makeClient()
        let model = StudySessionViewModel(deckID: 1, client: client)
        await model.start()
        #expect(model.remaining.reviewCount == 2)
        model.reveal()
        await model.answer(.good)
        #expect(model.reviewJoin == nil, "the answered review just left")

        await client.enqueue([
            Fixtures.card(Fixtures.basic, ["鳥", "bird"], id: 3),
            Fixtures.card(Fixtures.basic, ["魚", "fish"], id: 4),
        ])
        model.reveal()
        await model.answer(.good)
        #expect(model.remaining.reviewCount == 2)
        #expect(model.reviewJoin == ReviewJoin(count: 2, answer: 2))
        await model.undo()
        #expect(model.reviewJoin == nil)
    }

    @Test func initialCountsHoldUntilTheFirstCard() async {
        let seed = StudyCounts(newCount: 20, learnCount: 3, reviewCount: 669)
        let model = StudySessionViewModel(scope: .deck(1), client: makeClient(), initialCounts: seed)
        #expect(model.remaining == seed, "the toolbar lays out the opening screen's counts")
        await model.start()
        #expect(model.remaining == StudyCounts(reviewCount: 2), "the queue's own counts replace them")
    }

    @Test func questionRevealAnswerFinish() async {
        let client = makeClient()
        let model = StudySessionViewModel(deckID: 1, client: client)
        await model.start()
        #expect(model.phase.card?.id == 1)
        guard case .question = model.phase else { Issue.record("expected question"); return }

        // Answering before reveal is a no-op.
        await model.answer(.good)
        #expect(model.reviewedCount == 0)

        model.reveal()
        guard case .answer = model.phase else { Issue.record("expected answer"); return }
        await model.answer(.good)
        #expect(model.phase.card?.id == 2)
        #expect(model.reviewedCount == 1)

        model.reveal()
        await model.answer(.easy)
        #expect(model.phase == .finished)
        let log = await client.answerLog.map { "\($0.0):\($0.1.rawValue)" }
        #expect(log == ["1:3", "2:4"])
    }

    @Test func remainingFollowsTheQueue() async {
        let model = StudySessionViewModel(deckID: 1, client: makeClient())
        await model.start()
        #expect(model.remaining == StudyCounts(reviewCount: 2))
        model.reveal()
        await model.answer(.good)
        #expect(model.remaining == StudyCounts(reviewCount: 1))
        model.reveal()
        await model.answer(.good)
        #expect(model.remaining == StudyCounts())
    }

    @Test func againRequeuesAndUndoRestores() async {
        let client = makeClient()
        let model = StudySessionViewModel(deckID: 1, client: client)
        await model.start()
        model.reveal()
        await model.answer(.again)
        #expect(model.phase.card?.id == 2)

        await model.undo()
        #expect(model.phase.card?.id == 1)
        #expect(model.reviewedCount == 0)
        #expect(!model.canUndo)
        // Undo with nothing to undo leaves state alone.
        await model.undo()
        #expect(model.phase.card?.id == 1)
    }

    @Test func buryAndSuspendMoveOnWithoutCountingAReview() async throws {
        let client = makeClient()
        let model = StudySessionViewModel(deckID: 1, client: client)
        await model.start()
        await model.handle(.bury)
        #expect(model.phase.card?.id == 2)
        #expect(model.reviewedCount == 0)
        #expect(!model.canUndo)
        await model.handle(.suspend)
        #expect(model.phase == .finished)
        // Nothing is shown, so there is nothing to hide.
        await model.handle(.bury)
        #expect(model.phase == .finished)
        let rows = try await client.browserRows(for: [1, 2])
        #expect(rows.map(\.visibility) == [.buried, .suspended])
        #expect(try await client.restoreCards([1, 2]) == 2)
        #expect(try await client.restoreCards([1, 2]) == 0)
    }

    @Test func flagTogglesOnTheShownCard() async throws {
        let client = makeClient()
        let model = StudySessionViewModel(deckID: 1, client: client)
        await model.start()
        await model.handle(.flag(.red))
        #expect(model.phase.card?.flag == .red)
        guard case .question = model.phase else { Issue.record("flagging keeps the side"); return }
        model.reveal()
        await model.handle(.flag(.blue))
        #expect(model.phase.card?.flag == .blue)
        guard case .answer = model.phase else { Issue.record("flagging keeps the side"); return }
        // The same flag again clears it, as in Anki.
        await model.handle(.flag(.blue))
        #expect(model.phase.card?.flag == CardFlag.none)
        await model.handle(.flag(.green))
        #expect(try await client.browserRows(for: [1]).first?.flag == .green)
    }

    @Test func browserApplyReRunsTheSearch() async throws {
        let client = makeClient()
        let browser = BrowserViewModel(client: client)
        await browser.search()
        await browser.apply(.suspend, to: [1])
        #expect(browser.rows.first { $0.id == 1 }?.visibility == .suspended)
        await browser.apply(.restore, to: [1])
        #expect(browser.rows.first { $0.id == 1 }?.visibility == .active)
    }

    @Test func timeTakenUsesInjectedClock() async {
        final class Box: @unchecked Sendable { var now = Date(timeIntervalSince1970: 0) }
        let box = Box()
        let client = makeClient()
        let model = StudySessionViewModel(deckID: 1, client: client, now: { box.now })
        await model.start()
        box.now = Date(timeIntervalSince1970: 2.5)
        model.reveal()
        await model.answer(.hard)
        #expect(model.reviewedCount == 1)
        #expect(await client.answerLog.map(\.timeTakenMs) == [2_500])
    }

    @Test func timeAwayFromTheScreenIsNotAnswerTime() async {
        final class Box: @unchecked Sendable { var now = Date(timeIntervalSince1970: 0) }
        let box = Box()
        let client = makeClient()
        let model = StudySessionViewModel(deckID: 1, client: client, now: { box.now })
        await model.start()
        box.now = Date(timeIntervalSince1970: 2)
        model.setOnScreen(false)
        box.now = Date(timeIntervalSince1970: 300)
        model.setOnScreen(true)
        box.now = Date(timeIntervalSince1970: 301)
        model.reveal()
        box.now = Date(timeIntervalSince1970: 302)
        model.setOnScreen(false)
        box.now = Date(timeIntervalSince1970: 900)
        model.setOnScreen(true)
        box.now = Date(timeIntervalSince1970: 903)
        model.setOnScreen(false)
        await model.answer(.good)
        #expect(await client.answerLog.map(\.timeTakenMs) == [7_000])

        // The next card arrived while the screen was away, so its timer starts paused.
        box.now = Date(timeIntervalSince1970: 1_000)
        // Repeated reports of the same state change nothing.
        model.setOnScreen(true)
        model.setOnScreen(true)
        box.now = Date(timeIntervalSince1970: 1_004)
        model.setOnScreen(false)
        model.setOnScreen(false)
        box.now = Date(timeIntervalSince1970: 2_000)
        model.reveal()
        await model.answer(.good)
        #expect(await client.answerLog.map(\.timeTakenMs) == [7_000, 4_000])
    }

    @Test func editCommandTargetsCurrentNote() async {
        let model = StudySessionViewModel(deckID: 1, client: makeClient())
        await model.start()
        await model.handle(.edit)
        #expect(model.editingNoteID == 10)
    }

    @Test func emptyDeckFinishesImmediately() async {
        let model = StudySessionViewModel(deckID: 42, client: makeClient())
        await model.start()
        #expect(model.phase == .finished)
    }
}

@Suite struct StudyEstimateTests {
    @Test func roundsToWhatAnEstimateCanClaim() {
        #expect(StudyEstimate.label(seconds: 20) == "under a minute")
        #expect(StudyEstimate.label(seconds: 7 * 60 + 10) == "about 7 min")
        #expect(StudyEstimate.label(seconds: 23 * 60) == "about 25 min")
        #expect(StudyEstimate.label(seconds: 57 * 60) == "about 55 min")
        #expect(StudyEstimate.label(seconds: 57 * 60 + 40) == StudyEstimate.label(seconds: 60 * 60), "never “about 60 min”")
        #expect(StudyEstimate.label(seconds: 84 * 60) == StudyEstimate.label(seconds: 80 * 60))
    }
}

@Suite struct InputMappingTests {
    let card = Fixtures.card(Fixtures.basic, ["a", "b"])
    var question: StudyPhase { .question(card, timer: .paused(counted: 0)) }
    var answer: StudyPhase { .answer(card, timer: .paused(counted: 0)) }

    @Test func keyboard() {
        #expect(StudyKeyMap.command(forKey: " ", command: false, phase: question) == .reveal)
        #expect(StudyKeyMap.command(forKey: " ", command: false, phase: answer) == .answer(.good))
        #expect(StudyKeyMap.command(forKey: "1", command: false, phase: answer) == .answer(.again))
        #expect(StudyKeyMap.command(forKey: "4", command: false, phase: answer) == .answer(.easy))
        // Ratings only apply once the answer is visible.
        #expect(StudyKeyMap.command(forKey: "3", command: false, phase: question) == nil)
        #expect(StudyKeyMap.command(forKey: "5", command: false, phase: answer) == nil)
        #expect(StudyKeyMap.command(forKey: "z", command: true, phase: .finished) == .undo)
        #expect(StudyKeyMap.command(forKey: "E", command: false, phase: question) == .edit)
        #expect(StudyKeyMap.command(forKey: "-", command: false, phase: answer) == .bury)
        #expect(StudyKeyMap.command(forKey: "@", command: false, phase: question) == .suspend)
        #expect(StudyKeyMap.command(forKey: "1", command: true, phase: question) == .flag(.red))
        #expect(StudyKeyMap.command(forKey: "7", command: true, phase: answer) == .flag(.purple))
        // ⌘0 and ⌘8 name no flag, and with no card there is nothing to flag.
        #expect(StudyKeyMap.command(forKey: "0", command: true, phase: answer) == nil)
        #expect(StudyKeyMap.command(forKey: "8", command: true, phase: answer) == nil)
        #expect(StudyKeyMap.command(forKey: "1", command: true, phase: .finished) == nil)
        #expect(StudyKeyMap.command(forKey: "-", command: false, phase: .finished) == nil)
    }

    @Test func swipes() {
        #expect(StudySwipe.left.command(phase: question) == .reveal)
        #expect(StudySwipe.left.command(phase: answer) == .answer(.again))
        #expect(StudySwipe.right.command(phase: answer) == .answer(.good))
        #expect(StudySwipe.up.command(phase: .finished) == nil)
    }

    /// AnkiMobile tap zones: anywhere reveals; left half fails, right half passes.
    @Test func tapZones() {
        #expect(StudyTapZone.command(x: 0.1, phase: question) == .reveal)
        #expect(StudyTapZone.command(x: 0.9, phase: question) == .reveal)
        #expect(StudyTapZone.command(x: 0.2, phase: answer) == .answer(.again))
        #expect(StudyTapZone.command(x: 0.49, phase: answer) == .answer(.again))
        #expect(StudyTapZone.command(x: 0.5, phase: answer) == .answer(.good))
        #expect(StudyTapZone.command(x: 0.8, phase: answer) == .answer(.good))
        #expect(StudyTapZone.command(x: 0.5, phase: .finished) == nil)
        let doc = AnkiHTMLDocument.build(bodyHTML: "x", css: "", ord: 0, nightMode: false, platformClasses: "")
        #expect(doc.contains("messageHandlers.\(AnkiHTMLDocument.tapMessage)"))
        #expect(doc.contains(".tappable"))
    }

    /// Pass/fail: only Again and Good exist; 1 fails, 2 (the second button) and 3 pass,
    /// and the Hard/Easy shortcuts do nothing rather than logging grades the user hid.
    @Test func twoButtonMode() {
        #expect(AnswerButtons.two.ratings == [.again, .good])
        #expect(AnswerButtons.four.ratings == Rating.allCases)
        let key = { (k: String) in StudyKeyMap.command(forKey: k, command: false, phase: answer, buttons: .two) }
        #expect(key("1") == .answer(.again))
        #expect(key("2") == .answer(.good))
        #expect(key("3") == .answer(.good))
        #expect(key("4") == nil)
        #expect(key(" ") == .answer(.good))
        #expect(StudySwipe.left.command(phase: answer, buttons: .two) == .answer(.again))
        #expect(StudySwipe.right.command(phase: answer, buttons: .two) == .answer(.good))
        #expect(StudySwipe.up.command(phase: answer, buttons: .two) == nil)
        #expect(StudySwipe.down.command(phase: answer, buttons: .two) == nil)
    }
}

@MainActor
@Suite struct DeckAndBrowserTests {
    @Test func deckTreeOrdersChildrenUnderParents() {
        let rows = DeckListViewModel.tree([
            DeckSummary(id: 3, name: "Japanese::Mining", newCount: 0, learnCount: 0, reviewCount: 0),
            DeckSummary(id: 1, name: "Default", newCount: 0, learnCount: 0, reviewCount: 0),
            DeckSummary(id: 2, name: "Japanese", newCount: 0, learnCount: 0, reviewCount: 0),
            DeckSummary(id: 4, name: "Japanese::Kaishi", newCount: 0, learnCount: 0, reviewCount: 0),
        ])
        #expect(rows.map(\.title) == ["Default", "Japanese", "Kaishi", "Mining"])
        #expect(rows.map(\.depth) == [0, 0, 1, 1])
    }

    @Test func moveTargetsExcludeOwnSubtreeAndCurrentParent() {
        func deck(_ id: DeckID, _ name: String) -> DeckSummary {
            DeckSummary(id: id, name: name, newCount: 0, learnCount: 0, reviewCount: 0)
        }
        let decks = [deck(1, "Default"), deck(2, "A"), deck(3, "A::B"), deck(4, "A::B::C"), deck(5, "AB")]
        #expect(decks[2].moveTargets(in: decks).map(\.id) == [1, 5])
        #expect(decks[1].moveTargets(in: decks).map(\.id) == [1, 5])
        #expect(decks[3].moveTargets(in: decks).map(\.id) == [1, 2, 5])
    }

    @Test func deckEditsCarrySubdecksAndReload() async throws {
        func deck(_ id: DeckID, _ name: String) -> DeckSummary {
            DeckSummary(id: id, name: name, newCount: 0, learnCount: 0, reviewCount: 0)
        }
        let client = FakeMataCoreClient(decks: [deck(1, "Default"), deck(2, "A"), deck(3, "A::B"), deck(4, "Z")], notetypes: [], cards: [])
        let model = DeckListViewModel(client: client)
        await model.load()

        await model.renameDeck(deck(2, "A"), to: "Japanese")
        #expect(model.rows.map(\.deck.name) == ["Default", "Japanese", "Japanese::B", "Z"])

        await model.moveDeck(deck(2, "Japanese"), under: deck(4, "Z"))
        #expect(model.rows.map(\.deck.name) == ["Default", "Z", "Z::Japanese", "Z::Japanese::B"])

        await model.deleteDeck(deck(4, "Z"))
        #expect(model.rows.map(\.deck.name) == ["Default"])
        #expect(model.lastError == nil)
    }

    @Test func deckHierarchyHelpers() {
        func deck(_ id: DeckID, _ name: String, paused: Bool = false) -> DeckSummary {
            DeckSummary(id: id, name: name, newCount: 0, learnCount: 0, reviewCount: 0, isPaused: paused)
        }
        let decks = [deck(4, "B"), deck(3, "A::Y"), deck(1, "A", paused: true), deck(2, "A::X"), deck(5, "A::X::Deep")]
        #expect(DeckSummary.topLevel(in: decks).map(\.id) == [1, 4])
        #expect(decks[2].children(in: decks).map(\.title) == ["X", "Y"])
        #expect(decks[4].isPaused(in: decks), "subdecks follow a paused parent")
        #expect(!decks[0].isPaused(in: decks))
    }

    @Test func pausingLeavesTheDeckOutOfTheCollectionOverview() async throws {
        let client = FakeMataCoreClient(
            decks: [
                DeckSummary(id: 1, name: "A", newCount: 2, learnCount: 0, reviewCount: 3),
                DeckSummary(id: 2, name: "A::B", newCount: 1, learnCount: 0, reviewCount: 0),
                DeckSummary(id: 3, name: "C", newCount: 0, learnCount: 1, reviewCount: 0),
            ],
            notetypes: [],
            cards: []
        )
        let model = DeckListViewModel(client: client)
        await model.load()
        await model.loadOverview(.collection)
        #expect(model.overviews[.collection]?.counts.total == 7)
        #expect(model.tomorrow[.collection] == nil, "forecast only once caught up")

        await model.setPaused(try #require(model.deck(1)), true)
        #expect(model.deck(1)?.isPaused == true)
        await model.loadOverview(.collection)
        #expect(model.overviews[.collection]?.counts.total == 1)

        await model.setNewLimit(try #require(model.deck(3)), 7)
        #expect(model.deck(3)?.newPerDay == 7)
        await model.setPaused(try #require(model.deck(3)), true)
        await model.loadOverview(.collection)
        #expect(model.overviews[.collection]?.counts.total == 0)
        #expect(model.tomorrow[.collection] == StudyCounts())
        #expect(model.lastError == nil)
    }

    @Test func syncReportsOutcome() async {
        let model = DeckListViewModel(client: FakeMataCoreClient.preview())
        await model.sync()
        #expect(model.syncState == .done(.synced))
        #expect(model.rows.count == 1)
    }

    @Test func browserSearch() async {
        let model = BrowserViewModel(client: FakeMataCoreClient.preview())
        model.query = "cat"
        await model.search()
        #expect(model.rows.map(\.sortField) == ["猫"])
        #expect(model.rows.first?.deckName == "Japanese::Mining")
    }

    @Test func fakeClientRejectsUnsafeMediaNames() async {
        let client = FakeMataCoreClient.preview()
        await #expect(throws: MataCoreError.self) { try await client.mediaData(named: "../x") }
    }

    /// Answering stops audio; a play still fetching its media then must not start (or
    /// report) anything over the next card.
    @Test func stoppedAudioDropsAPlayStillFetching() async {
        let audio = AudioPlaybackController(client: FakeMataCoreClient.preview())
        let playing = Task { await audio.play("missing.mp3") }
        // Lets `play` run up to its hop to the client actor before stopping.
        await Task.yield()
        audio.stop()
        await playing.value
        #expect(audio.lastError == nil)
        #expect(audio.playingFilename == nil)

        await audio.play("missing.mp3")
        #expect(audio.lastError != nil, "a play after stop still runs")
    }
}

/// Delegates to a fake and, whenever the next card is fetched, records what the study
/// screen shows meanwhile.
private actor PhaseProbeClient: MataCoreClient {
    let inner: FakeMataCoreClient
    let probe: @MainActor @Sendable () -> StudyPhase
    private(set) var seen: [StudyPhase] = []

    init(inner: FakeMataCoreClient, probe: @escaping @MainActor @Sendable () -> StudyPhase) {
        self.inner = inner
        self.probe = probe
    }

    func nextCard(in scope: StudyScope) async throws -> StudyCard? {
        seen.append(await probe())
        return try await inner.nextCard(in: scope)
    }
    func studyOverview(_ scope: StudyScope) async throws -> StudyOverview { try await inner.studyOverview(scope) }
    func nextDayCounts(_ scope: StudyScope) async throws -> StudyCounts { try await inner.nextDayCounts(scope) }
    func setDeckPaused(_ deckID: DeckID, _ paused: Bool) async throws { try await inner.setDeckPaused(deckID, paused) }
    func setDeckNewLimit(_ deckID: DeckID, _ limit: Int) async throws { try await inner.setDeckNewLimit(deckID, limit) }

    func decks() async throws -> [DeckSummary] { try await inner.decks() }
    func createDeck(named name: String) async throws -> DeckSummary { try await inner.createDeck(named: name) }
    func renameDeck(_ deckID: DeckID, to name: String) async throws { try await inner.renameDeck(deckID, to: name) }
    func moveDecks(_ deckIDs: [DeckID], under parentID: DeckID?) async throws -> Int {
        try await inner.moveDecks(deckIDs, under: parentID)
    }
    func deleteDecks(_ deckIDs: [DeckID]) async throws -> DeckDeletion { try await inner.deleteDecks(deckIDs) }
    func notetypes() async throws -> [Notetype] { try await inner.notetypes() }
    func htmlNotetypes() async throws -> Set<NotetypeID> { try await inner.htmlNotetypes() }
    func setNotetypeHTML(_ notetypeID: NotetypeID, _ html: Bool) async throws {
        try await inner.setNotetypeHTML(notetypeID, html)
    }
    func answer(card cardID: CardID, rating: Rating, timeTakenMs: Int64) async throws -> AnswerOutcome {
        try await inner.answer(card: cardID, rating: rating, timeTakenMs: timeTakenMs)
    }
    func undoLastReview() async throws -> UndoOutcome { try await inner.undoLastReview() }
    func suspendCards(_ cardIDs: [CardID]) async throws -> Int { try await inner.suspendCards(cardIDs) }
    func buryCards(_ cardIDs: [CardID]) async throws -> Int { try await inner.buryCards(cardIDs) }
    func restoreCards(_ cardIDs: [CardID]) async throws -> Int { try await inner.restoreCards(cardIDs) }
    func setFlag(_ flag: CardFlag, on cardIDs: [CardID]) async throws -> Int { try await inner.setFlag(flag, on: cardIDs) }
    func findCards(query: String) async throws -> [CardID] { try await inner.findCards(query: query) }
    func browserRows(for cardIDs: [CardID]) async throws -> [BrowserRow] { try await inner.browserRows(for: cardIDs) }
    func browseCards(
        query: String,
        mode: BrowserSearchMode,
        sort: BrowserSortField,
        order: BrowserSortOrder,
        offset: Int,
        limit: Int?
    ) async throws -> BrowseResult<BrowserRow> {
        try await inner.browseCards(query: query, mode: mode, sort: sort, order: order, offset: offset, limit: limit)
    }
    func browseNotes(
        query: String,
        mode: BrowserSearchMode,
        sort: BrowserSortField,
        order: BrowserSortOrder,
        offset: Int,
        limit: Int?
    ) async throws -> BrowseResult<NoteBrowserRow> {
        try await inner.browseNotes(query: query, mode: mode, sort: sort, order: order, offset: offset, limit: limit)
    }
    func note(id: NoteID) async throws -> Note { try await inner.note(id: id) }
    func updateNoteFields(noteID: NoteID, fields: [String: String]) async throws {
        try await inner.updateNoteFields(noteID: noteID, fields: fields)
    }
    func updateNote(noteID: NoteID, fields: [String: String], tags: [String]) async throws {
        try await inner.updateNote(noteID: noteID, fields: fields, tags: tags)
    }
    func deleteNotes(_ noteIDs: [NoteID]) async throws -> DeleteNotesResult {
        try await inner.deleteNotes(noteIDs)
    }
    func addTags(noteIDs: [NoteID], tags: [String]) async throws { try await inner.addTags(noteIDs: noteIDs, tags: tags) }
    func removeTags(noteIDs: [NoteID], tags: [String]) async throws { try await inner.removeTags(noteIDs: noteIDs, tags: tags) }
    func tags() async throws -> [String] { try await inner.tags() }
    func changeDeck(cardIDs: [CardID], to deckID: DeckID) async throws -> Int {
        try await inner.changeDeck(cardIDs: cardIDs, to: deckID)
    }
    func forgetCards(_ cardIDs: [CardID], restoreOriginalPosition: Bool) async throws -> Int {
        try await inner.forgetCards(cardIDs, restoreOriginalPosition: restoreOriginalPosition)
    }
    func repositionNewCards(
        _ cardIDs: [CardID],
        start: Int64,
        step: Int64,
        randomize: Bool,
        shift: Bool
    ) async throws -> Int {
        try await inner.repositionNewCards(cardIDs, start: start, step: step, randomize: randomize, shift: shift)
    }
    func findAndReplace(
        noteIDs: [NoteID],
        fieldName: String?,
        pattern: String,
        replacement: String,
        useRegex: Bool,
        ignoreCase: Bool
    ) async throws -> FindReplaceResult {
        try await inner.findAndReplace(
            noteIDs: noteIDs,
            fieldName: fieldName,
            pattern: pattern,
            replacement: replacement,
            useRegex: useRegex,
            ignoreCase: ignoreCase
        )
    }
    func cardDetail(cardID: CardID) async throws -> CardDetail { try await inner.cardDetail(cardID: cardID) }
    func renderCard(cardID: CardID) async throws -> StudyCard { try await inner.renderCard(cardID: cardID) }
    func canAddNote(deckID: DeckID, notetypeID: NotetypeID, fields: [String], tags: [String]) async throws -> DuplicateCheckResult {
        try await inner.canAddNote(deckID: deckID, notetypeID: notetypeID, fields: fields, tags: tags)
    }
    func mediaData(named filename: String) async throws -> Data? { try await inner.mediaData(named: filename) }
    func storeMedia(filename: String, data: Data) async throws { try await inner.storeMedia(filename: filename, data: data) }
    nonisolated func sync() -> AsyncThrowingStream<SyncProgress, Error> { inner.sync() }
    nonisolated func fullSync(_ direction: FullSyncDirection) -> AsyncThrowingStream<SyncProgress, Error> {
        inner.fullSync(direction)
    }
    func serverFeatures() async throws -> ServerFeatures { try await inner.serverFeatures() }
    func forgetStudyDays() async throws { try await inner.forgetStudyDays() }
    func backupStatus() async throws -> BackupStatus? { try await inner.backupStatus() }
    func resolveBackup(snapshotID: String, resolution: BackupResolution) async throws -> BackupDecision {
        try await inner.resolveBackup(snapshotID: snapshotID, resolution: resolution)
    }
}

@MainActor
@Suite struct StudyTransitionTests {
    /// Between cards the answered card stays on screen (no spinner, no toolbar flicker);
    /// only the very first load, with nothing to hold, shows `.loading`.
    @Test func transitionsHoldTheShownCard() async {
        let inner = FakeMataCoreClient(
            decks: [DeckSummary(id: 1, name: "Default", newCount: 2, learnCount: 0, reviewCount: 0)],
            notetypes: [Fixtures.basic],
            cards: [
                Fixtures.card(Fixtures.basic, ["猫", "cat"], id: 1),
                Fixtures.card(Fixtures.basic, ["犬", "dog"], id: 2),
            ]
        )
        var model: StudySessionViewModel?
        let client = PhaseProbeClient(inner: inner) { model?.phase ?? .idle }
        let study = StudySessionViewModel(deckID: 1, client: client)
        model = study
        await study.start()
        study.reveal()
        await study.answer(.good)
        await study.undo()
        await study.reloadCurrent()
        let seen = await client.seen
        guard seen.count == 4 else { Issue.record("fetches: \(seen)"); return }
        #expect(seen[0] == .loading)
        for phase in seen.dropFirst() {
            guard case .advancing = phase else { Issue.record("expected the shown card held, got \(phase)"); continue }
        }
        guard case .advancing(let held, .answer) = seen[1] else { Issue.record("answer holds its answer side"); return }
        #expect(held.id == 1)
    }

    @Test func leechNoticeFollowsAnswerAndClearsOnUndo() async {
        let client = FakeMataCoreClient(
            decks: [DeckSummary(id: 1, name: "Default", newCount: 2, learnCount: 0, reviewCount: 0)],
            notetypes: [Fixtures.basic],
            cards: [
                Fixtures.card(Fixtures.basic, ["猫", "cat"], id: 1),
                Fixtures.card(Fixtures.basic, ["犬", "dog"], id: 2),
            ]
        )
        await client.setLeechOnAgain(.tagOnly, for: 1)
        await client.setLeechOnAgain(.suspend, for: 2)

        let session = StudySessionViewModel(deckID: 1, client: client)
        await session.start()
        #expect(session.leechNotice == nil)

        session.reveal()
        await session.answer(.again)
        #expect(session.leechNotice == LeechNotice(action: .tagOnly, answer: 1))
        #expect(LeechNoticeView.message(for: .tagOnly) == "Card is a leech")

        // Next card is 2 (since 1 was re-queued at the back).
        session.reveal()
        await session.answer(.again)
        #expect(session.leechNotice == LeechNotice(action: .suspend, answer: 2))
        #expect(LeechNoticeView.message(for: .suspend) == "Card is a leech — suspended")

        // Undo clears the notice.
        await session.undo()
        #expect(session.leechNotice == nil)
    }
}

@Suite struct AppearanceTests {
    @Test func systemFollowsTheDeviceAndExplicitChoicesOverrideIt() {
        for scheme in [ColorScheme.light, .dark] {
            #expect(Appearance.light.theme(for: scheme) == .light)
            #expect(Appearance.dark.theme(for: scheme) == .dark)
        }
        #expect(Appearance.system.theme(for: .light) == .light)
        #expect(Appearance.system.theme(for: .dark) == .dark)
        #expect(Appearance.system.colorScheme == nil)
        #expect(Appearance.allCases == [.system, .light, .dark])
        // A theme stored before sepia was dropped falls back to the default.
        #expect(Appearance(rawValue: "sepia") == nil)
        #expect(MataTheme.dark.isNightMode && !MataTheme.light.isNightMode)
    }
}

@MainActor
@Suite struct BrowserPhase2Tests {
    @Test func queryBuilderQuotesNegatesCombinesAndSuggests() {
        #expect(BrowserQueryBuilder.deckTerm("Japanese::Core 2k") == "deck:\"Japanese::Core 2k\"")
        #expect(BrowserQueryBuilder.apply(term: "is:due", to: "", negate: false, append: false) == "is:due")
        #expect(BrowserQueryBuilder.apply(term: "is:suspended", to: "is:due", negate: true, append: true) == "is:due -is:suspended")

        let decks = [DeckSummary(id: 1, name: "Japanese::Core", newCount: 0, learnCount: 0, reviewCount: 0, cardCount: 0)]
        let suggestions = BrowserQueryBuilder.suggestions(for: "deck:jap", decks: decks, tags: ["vocab"], notetypes: [])
        #expect(suggestions == ["deck:Japanese::Core"])
        let tagSuggestions = BrowserQueryBuilder.suggestions(for: "is:due tag:vo", decks: decks, tags: ["vocab"], notetypes: [])
        #expect(tagSuggestions == ["is:due tag:vocab"])
        let buried = BrowserQueryBuilder.suggestions(for: "is:buried-", decks: decks, tags: [], notetypes: [])
        #expect(buried == ["is:buried-manually", "is:buried-sibling"])
        let rated = BrowserQueryBuilder.suggestions(for: "prop:r", decks: decks, tags: [], notetypes: [])
        #expect(rated == ["prop:reps>", "prop:rated>-7", "prop:resched>-7"])
    }

    @Test func autoSavePersistsAtomicallyAndStaysInEditingPhase() async throws {
        let basic = Notetype(id: 1, name: "Basic", fields: ["Front", "Back"], templates: [])
        let client = FakeMataCoreClient(
            decks: [DeckSummary(id: 1, name: "Default", newCount: 1, learnCount: 0, reviewCount: 0, cardCount: 1)],
            notetypes: [basic],
            cards: [],
            notes: [Note(id: 10, notetypeID: 1, fields: ["猫", "cat"], tags: ["n5"])]
        )
        let editor = NoteEditorViewModel(target: .existing(10), client: client)
        await editor.load()
        editor.fields[1].value = "cat (neko)"
        editor.tagsText = "n5 animals"
        let saved = await editor.autoSaveIfNeeded()
        #expect(saved)
        #expect(editor.phase == .editing)
        #expect(editor.autoSaveStatus == .saved)
        #expect(!editor.hasChanges)
        let updated = try await client.note(id: 10)
        #expect(updated.fields == ["猫", "cat (neko)"])
        #expect(updated.tags == ["animals", "n5"])
    }

    @Test func formattingClozeAndMediaMarkupHelpers() {
        #expect(FieldEditorFormatting.apply(.bold, to: "word") == "<b>word</b>")
        #expect(FieldEditorFormatting.apply(.italic, to: "word") == "<i>word</i>")
        #expect(FieldEditorFormatting.apply(.code, to: "x") == "<code>x</code>")
        #expect(FieldEditorFormatting.apply(.clozeNext, to: "Tokyo") == "{{c1::Tokyo}}")
        let withTwo = "{{c1::Tokyo}} is in Japan"
        #expect(FieldEditorFormatting.nextClozeIndex(in: withTwo) == 2)
        let r = withTwo.range(of: "Japan")
        #expect(FieldEditorFormatting.apply(.clozeNext, to: withTwo, range: r) == "{{c1::Tokyo}} is in {{c2::Japan}}")
        #expect(FieldEditorFormatting.apply(.clozeSame, to: withTwo, range: r) == "{{c1::Tokyo}} is in {{c1::Japan}}")
        #expect(FieldEditorFormatting.apply(.clearFormatting, to: "<b>hi</b> <img src=\"a.png\">") == "hi <img src=\"a.png\">")
        #expect(FieldEditorFormatting.mediaMarkup(for: "clip.mp3") == "[sound:clip.mp3]")
        #expect(FieldEditorFormatting.mediaMarkup(for: "photo.jpg") == "<img src=\"photo.jpg\">")
    }

    @Test func stickyPinnedFieldsDuplicateWarningAndAttachMedia() async throws {
        let basic = Notetype(id: 1, name: "Basic", fields: ["Front", "Back"], templates: [])
        let client = FakeMataCoreClient(
            decks: [DeckSummary(id: 1, name: "Default", newCount: 1, learnCount: 0, reviewCount: 0, cardCount: 1)],
            notetypes: [basic],
            cards: [],
            notes: [Note(id: 10, notetypeID: 1, fields: ["猫", "cat"], tags: ["n5"])]
        )
        let vm = NoteEditorViewModel(target: .new(notetypeID: 1, deckID: 1), client: client) { _, _, _, _ in 99 }
        await vm.load()
        #expect(vm.availableTags == ["n5"])

        // Live duplicate check flags existing first field.
        vm.fields[0].value = "猫"
        await vm.checkDuplicateNow()
        #expect(vm.duplicateWarning != nil)

        vm.fields[0].value = "犬"
        vm.fields[1].value = "Source: Genki 1"
        await vm.checkDuplicateNow()
        #expect(vm.duplicateWarning == nil)

        // Pin Back field, save, startAnother: Back stays, Front clears.
        vm.togglePin(fieldName: "Back")
        let markup = try await vm.attachMedia(filename: "dog.png", data: Data([1, 2, 3]))
        #expect(markup == "<img src=\"dog.png\">")
        #expect(try await client.mediaData(named: "dog.png") == Data([1, 2, 3]))

        vm.startAnother()
        #expect(vm.fields[0].value.isEmpty)
        #expect(vm.fields[1].value == "Source: Genki 1")
    }
}
