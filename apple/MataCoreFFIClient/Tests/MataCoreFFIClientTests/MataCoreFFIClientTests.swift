import Foundation
import MataCore
import MataUI
import SQLite3
import Testing

@testable import MataCoreFFIClient

private func temporaryDirectory() throws -> URL {
    let url = FileManager.default.temporaryDirectory
        .appending(path: "mata-client-tests-\(UUID().uuidString)", directoryHint: .isDirectory)
    try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
    return url
}

private func openScheduled(_ dir: URL, timeZone: TimeZone = TimeZone(secondsFromGMT: 0)!) async throws -> MataCoreFFIClient {
    try await MataCoreFFIClient.open(directory: dir, timeZone: timeZone)
}

private func addBasic(_ client: MataCoreFFIClient, deck: DeckID, front: String, back: String) async throws -> NoteInfo {
    let basic = try #require(try await client.notetypes().first { $0.name == "Basic" })
    return try await client.collection.addNote(input: NewNoteInput(
        deckId: deck, notetypeId: basic.id, fields: [front, back], tags: ["swift"], allowDuplicate: false
    ))
}

@Test func studyThroughTheClientProtocol() async throws {
    let dir = try temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: dir) }
    let client = try await openScheduled(dir)

    let deck = try await client.createDeck(named: "Japanese::Vocab")
    let note = try await addBasic(client, deck: deck.id, front: "<b>水</b>", back: "water")
    let decks = try await client.decks()
    #expect(decks.first { $0.name == "Japanese" }?.newCount == 1)

    let core: any MataCoreClient = client
    let card = try #require(try await core.nextCard(in: .deck(deck.id)))
    #expect(card.id == note.cardIds.first)
    #expect(card.notetype.name == "Basic")
    #expect(card.field(named: "Back") == "water")
    #expect(card.questionHTML == "<b>水</b>")
    #expect(card.notetype.css.contains(".card"))
    #expect(card.nextIntervals[.again] == "1m")
    #expect(card.nextIntervals[.good] == "10m")

    let step = try await core.answer(card: card.id, rating: .good, timeTakenMs: 1_200)
    #expect(step.interval == -600, "learning steps use Anki's negative-seconds convention")
    let easy = try await core.answer(card: card.id, rating: .easy, timeTakenMs: 900)
    #expect(easy.interval >= 1)
    // The RWKV fork's repeat spacing: a lone card just answered waits for other answers.
    #expect(try await core.nextCard(in: .deck(deck.id)) == nil)

    let undo = try await core.undoLastReview()
    #expect(undo.restoredCardID == card.id)
    #expect(undo.removedRevlogID == easy.revlogID)
    // Back in learning, its Good answer under 30 s ago. Spacing would hold it, but with
    // nothing else left to show the queue releases it rather than end the session.
    #expect(try await core.nextCard(in: .deck(deck.id))?.id == card.id)

    try await core.updateNoteFields(noteID: note.id, fields: ["Back": "水 (water)"])
    #expect(try await core.note(id: note.id).fields == ["<b>水</b>", "水 (water)"])
    await #expect(throws: MataCoreError.self) {
        try await core.updateNoteFields(noteID: note.id, fields: ["Nope": "x"])
    }

    let found = try await core.findCards(query: "deck:Japanese")
    let rows = try await core.browserRows(for: found)
    #expect(rows.map(\.sortField) == ["水"])
    #expect(rows.first?.deckName == "Japanese::Vocab")
}

/// A collection whose review history the model has not replayed (after a full download
/// or a model change) reports the replay's end, which is when the apps reload the review
/// counts they show.
@Test(.timeLimit(.minutes(1))) func coldOpenReportsTheHistoryReplay() async throws {
    let dir = try temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: dir) }
    do {
        let client = try await openScheduled(dir)
        let deck = try await client.createDeck(named: "Replay")
        for (front, back) in [("水", "water"), ("火", "fire"), ("木", "tree")] {
            let note = try await addBasic(client, deck: deck.id, front: front, back: back)
            let card = try #require(note.cardIds.first)
            _ = try await client.answer(card: card, rating: .easy, timeTakenMs: 1_000)
        }
    }
    // The RWKV cache lives in the device-local sidecar; a full download arrives without it.
    try FileManager.default.removeItem(at: dir.appending(path: "mata_state.db"))
    let cold = try await openScheduled(dir)
    var seen: [SchedulerReplay] = []
    for await replay in cold.schedulerReplays {
        seen.append(replay)
        if case .running = replay { continue }
        break
    }
    #expect(seen.last == .finished, "\(seen)")
}

@Test func deckEditsThroughTheClientProtocol() async throws {
    let dir = try temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: dir) }
    let client = try await openScheduled(dir)
    let core: any MataCoreClient = client

    let vocab = try await core.createDeck(named: "Japanese::Vocab")
    let other = try await core.createDeck(named: "Other")
    _ = try await addBasic(client, deck: vocab.id, front: "水", back: "water")
    _ = try await addBasic(client, deck: other.id, front: "火", back: "fire")
    let japanese = try #require(try await core.decks().first { $0.name == "Japanese" })

    try await core.renameDeck(japanese.id, to: "日本語")
    #expect(try await core.decks().map(\.name).contains("日本語::Vocab"))

    #expect(try await core.moveDecks([other.id], under: japanese.id) == 1)
    #expect(try await core.decks().map(\.name).contains("日本語::Other"))
    #expect(try await core.moveDecks([other.id], under: nil) == 1)

    // Study first: the review session holds state about the cards the deletion removes.
    let card = try #require(try await core.nextCard(in: .deck(vocab.id)))
    _ = try await core.answer(card: card.id, rating: .good, timeTakenMs: 1_000)

    let deletion = try await core.deleteDecks([japanese.id])
    #expect(deletion == DeckDeletion(removedDecks: 2, removedCards: 1))
    let names = try await core.decks().map(\.name)
    // Default is empty next to another top-level deck, so it is hidden as in Anki.
    #expect(names == ["Other"])
    #expect(try await core.findCards(query: "deck:*").count == 1)
    await #expect(throws: MataCoreError.nothingToUndo) { try await core.undoLastReview() }

    // The deletion is on disk, not only in the open collection.
    let reopened = try await openScheduled(dir)
    #expect(try await reopened.decks().map(\.name) == ["Other"])
}

/// The deck's study estimate after one Good answer to its first card, taking `answer`'s
/// recorded time.
@MainActor
private func estimateAfterOneAnswer(
    _ answer: (any MataCoreClient, DeckID) async throws -> Void
) async throws -> Int? {
    let dir = try temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: dir) }
    let client = try await openScheduled(dir)
    let deck = try await client.createDeck(named: "Timer")
    for (front, back) in [("水", "water"), ("火", "fire"), ("木", "tree")] {
        _ = try await addBasic(client, deck: deck.id, front: front, back: back)
    }
    try await answer(client, deck.id)
    return try await client.studyOverview(.deck(deck.id)).estimatedSeconds
}

/// The deck screen's estimate comes from recorded answer times, so time with the study
/// screen away must not reach it.
@MainActor
@Test func timeAwayFromStudyStaysOutOfTheEstimate() async throws {
    let studied = try await estimateAfterOneAnswer { client, deck in
        final class Box: @unchecked Sendable { var now = Date(timeIntervalSince1970: 0) }
        let box = Box()
        let session = StudySessionViewModel(deckID: deck, client: client, now: { box.now })
        await session.start()
        box.now = Date(timeIntervalSince1970: 1)
        session.setOnScreen(false)
        box.now = Date(timeIntervalSince1970: 200)
        session.setOnScreen(true)
        box.now = Date(timeIntervalSince1970: 202)
        session.reveal()
        await session.answer(.good)
        #expect(session.reviewedCount == 1)
    }
    func answered(ms: Int64) async throws -> Int? {
        try await estimateAfterOneAnswer { client, deck in
            let card = try #require(try await client.nextCard(in: .deck(deck)))
            _ = try await client.answer(card: card.id, rating: .good, timeTakenMs: ms)
        }
    }
    #expect(studied != nil)
    #expect(studied == (try await answered(ms: 3_000)))
    #expect(studied != (try await answered(ms: 202_000)))
}

@Test func errorsMapToMataCoreError() async throws {
    let dir = try temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: dir) }
    let client = try await MataCoreFFIClient.open(directory: dir)
    let core: any MataCoreClient = client
    await #expect(throws: MataCoreError.self) { try await core.note(id: 42) }

    #expect(try await client.model().label == "sm113")
    await #expect(throws: MataCoreError.nothingToUndo) { try await core.undoLastReview() }

    // Syncing before login fails without touching the network.
    var failed = false
    do {
        for try await _ in core.sync() {}
    } catch let error as MataCoreError {
        if case .sync = error { failed = true }
    }
    #expect(failed)
}

@Test func reviewActivityWalksHistoryPastTheWindowForTheStreak() async throws {
    let dir = try temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: dir) }
    let client = try await openScheduled(dir, timeZone: .current)
    let deck = try await client.createDeck(named: "Streak")
    let note = try await addBasic(client, deck: deck.id, front: "日", back: "day")
    let cardID = try #require(note.cardIds.first)
    _ = try await client.answer(card: cardID, rating: .good, timeTakenMs: 1_400)

    let today = try await client.reviewActivity(days: 3)
    #expect(today.dailyReviews == [0, 0, 1])
    #expect(today.dailyAnswerMs == [0, 0, 1_400])
    #expect(today.todayAnswerMs == 1_400)
    #expect(today.currentStreak == 1)
    #expect(today.rolloverHour == 4)

    // Tomorrow, with a one-day window: the streak comes from the walk into older history.
    let tomorrow = try StudyCalendar(calendar: .current, rolloverHour: 4).dayStart(today.todayStart, offsetBy: 1)
    let later = try await client.reviewActivity(days: 1, now: tomorrow + 60)
    #expect(later.dailyReviews == [0])
    #expect(later.streakBeforeToday == 1)
    #expect(later.currentStreak == 1)
    await #expect(throws: MataCoreError.self) { try await client.reviewActivity(days: 0) }
}

@Test func studyDayCarriesEachAnswersQueueAndScope() async throws {
    let dir = try temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: dir) }
    let client = try await openScheduled(dir, timeZone: .current)
    let japanese = try await client.createDeck(named: "Japanese")
    let spanish = try await client.createDeck(named: "Spanish")
    let kanji = try #require(try await addBasic(client, deck: japanese.id, front: "日", back: "day").cardIds.first)
    _ = try await addBasic(client, deck: japanese.id, front: "月", back: "moon")
    let word = try #require(try await addBasic(client, deck: spanish.id, front: "sol", back: "sun").cardIds.first)
    _ = try await client.nextCard(in: .collection)
    _ = try await client.answer(card: kanji, rating: .good, timeTakenMs: 1_000)
    _ = try await client.answer(card: word, rating: .again, timeTakenMs: 1_000)

    let all = try await client.studyDay(.collection, daysAgo: 0)
    #expect(all.steps.map(\.rating) == [.good, .again])
    #expect(all.steps.allSatisfy { $0.inScope && $0.left != nil })
    #expect(all.start <= all.steps[0].answeredAt && all.steps[1].answeredAt < all.end)

    let deck = try await client.studyDay(.deck(japanese.id), daysAgo: 0)
    #expect(deck.steps.map(\.inScope) == [true, false])
    // Only the Japanese cards: one new card left, the answered one learning.
    #expect(deck.steps.last?.left?.newCount == 1)
    #expect(deck.steps.last.map { $0.left!.total } == 2)

    #expect(try await client.studyDay(.collection, daysAgo: 1).steps.isEmpty)
    await #expect(throws: MataCoreError.self) { try await client.studyDay(.collection, daysAgo: -1) }
}

@Test func intervalLabels() {
    #expect(IntervalLabel.format(seconds: 60) == "1m")
    #expect(IntervalLabel.format(seconds: 330) == "6m")
    #expect(IntervalLabel.format(seconds: 4 * 86_400) == "4d")
    #expect(IntervalLabel.format(seconds: 45 * 86_400) == "1.5mo")
    #expect(IntervalLabel.format(seconds: 730 * 86_400) == "2y")
}

@Test func htmlNotetypeChoicesPersist() async throws {
    let dir = try temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: dir) }
    let basicID: NotetypeID
    do {
        let client = try await MataCoreFFIClient.open(directory: dir, timeZone: TimeZone(secondsFromGMT: 0)!)
        let basic = try #require(try await client.notetypes().first { $0.name == "Basic" })
        #expect(basic.fieldIDs.allSatisfy { $0 != nil }, "stock notetypes carry Anki field ids")
        basicID = basic.id
        try await client.setNotetypeHTML(basicID, true)
        await #expect(throws: MataCoreError.self) { try await client.setNotetypeHTML(-1, true) }
    }
    let reopened = try await MataCoreFFIClient.open(directory: dir, timeZone: TimeZone(secondsFromGMT: 0)!)
    #expect(try await reopened.htmlNotetypes() == [basicID])
    try await reopened.setNotetypeHTML(basicID, false)
    #expect(try await reopened.htmlNotetypes().isEmpty)
}

@Test func collectionStudyLeavesPausedDecksOut() async throws {
    let dir = try temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: dir) }
    let client = try await openScheduled(dir)
    let kaishi = try await client.createDeck(named: "Japanese::Kaishi")
    let spanish = try await client.createDeck(named: "Spanish")
    _ = try await addBasic(client, deck: kaishi.id, front: "水", back: "water")
    _ = try await addBasic(client, deck: spanish.id, front: "agua", back: "water")

    #expect(try await client.studyOverview(.collection).counts.total == 2)
    try await client.setDeckPaused(spanish.id, true)
    #expect(try await client.studyOverview(.collection).counts.total == 1)
    #expect(try await client.decks().first { $0.id == spanish.id }?.isPaused == true)
    let card = try #require(try await client.nextCard(in: .collection))
    #expect(card.deckID == kaishi.id)

    let japanese = try #require(try await client.decks().first { $0.name == "Japanese" })
    try await client.setDeckNewLimit(japanese.id, 0)
    #expect(try await client.decks().first { $0.id == japanese.id }?.newPerDay == 0)
    #expect(try await client.studyOverview(.collection).counts.total == 0)
    #expect(try await client.nextDayCounts(.collection).total == 0)
    await #expect(throws: MataCoreError.self) { try await client.setDeckNewLimit(japanese.id, -1) }
}
@MainActor
@Test func studySessionShowsLeechNoticeThroughRealFFIAndClearsOnUndo() async throws {
    let dir = try temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: dir) }

    let deckID: DeckID
    let noteID: NoteID
    let cardID: CardID
    do {
        let setup = try await openScheduled(dir)
        let deck = try await setup.createDeck(named: "Leeches")
        deckID = deck.id
        let note = try await addBasic(setup, deck: deckID, front: "難", back: "difficult")
        noteID = note.id
        cardID = try #require(note.cardIds.first)
    }

    // Put the card one lapse below the default leech threshold (8) in the review queue.
    var db: OpaquePointer?
    #expect(sqlite3_open(dir.appending(path: "collection.anki2").path, &db) == SQLITE_OK)
    defer { sqlite3_close(db) }
    let sql = "UPDATE cards SET type = 2, queue = 2, due = 0, ivl = 5, reps = 10, lapses = 7 WHERE id = \(cardID);"
    #expect(sqlite3_exec(db, sql, nil, nil, nil) == SQLITE_OK)

    let client = try await openScheduled(dir)
    let session = StudySessionViewModel(deckID: deckID, client: client)
    await session.start()
    session.reveal()
    await session.answer(.again)

    #expect(session.leechNotice == LeechNotice(action: .tagOnly, answer: 1))
    let tagged = try await client.note(id: noteID)
    #expect(tagged.tags.contains("leech"))

    await session.undo()
    #expect(session.leechNotice == nil)
    let restored = try await client.note(id: noteID)
    #expect(!restored.tags.contains("leech"))
}

@Test @MainActor func browserAndEditorRealFFIFlow() async throws {
    let dir = try temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: dir) }
    let client = try await MataCoreFFIClient.open(directory: dir, timeZone: TimeZone(secondsFromGMT: 0)!)
    let deckA = try await client.createDeck(named: "Japanese::Core")
    let deckB = try await client.createDeck(named: "Archive")
    let noteA = try await addBasic(client, deck: deckA.id, front: "<b>カタカナ</b>", back: "katakana").id
    let noteB = try await addBasic(client, deck: deckA.id, front: "Alpha", back: "first").id

    // Smart search via BrowserViewModel matches hiragana against HTML-wrapped katakana.
    let browser = BrowserViewModel(client: client)
    browser.query = "かたかな"
    await browser.search()
    #expect(browser.totalCount == 1)
    #expect(browser.rows.first?.noteID == noteA)
    #expect(browser.rows.first?.sortField == "カタカナ")
    #expect(browser.rows.first?.deckName == "Japanese::Core")

    // Atomic edit via NoteEditorViewModel records a single history revision.
    let editor = NoteEditorViewModel(target: .existing(noteA), client: client)
    await editor.load()
    editor.fields[0].value = "<b>カタカナ</b>!"
    editor.tagsText = "vocab jlpt"
    await editor.save()
    #expect(try await client.noteHistory(noteA).count == 1)
    #expect(try await client.tags().contains("vocab"))

    // Change deck, find & replace, browse notes, then delete via BrowserViewModel.
    let allCards = try await client.browseCards(
        query: "", mode: .smart, sort: .sortField, order: .ascending, offset: 0, limit: nil
    )
    #expect(allCards.totalCount == 2)
    let cardB = try #require(allCards.rows.first { $0.noteID == noteB }?.id)
    #expect(try await client.changeDeck(cardIDs: [cardB], to: deckB.id) == 1)
    let replaced = try await client.findAndReplace(
        noteIDs: [noteB], fieldName: "Back", pattern: "first", replacement: "1st", useRegex: false, ignoreCase: false
    )
    #expect(replaced.updatedNotes == 1)
    #expect(try await client.note(id: noteB).fields[1] == "1st")

    let notesPage = try await client.browseNotes(
        query: "deck:Archive", mode: .anki, sort: .sortField, order: .ascending, offset: 0, limit: nil
    )
    #expect(notesPage.totalCount == 1)
    #expect(notesPage.rows.first?.id == noteB)

    // Delete noteB through BrowserViewModel and confirm the visible list drops it.
    browser.query = ""
    await browser.search()
    #expect(browser.rows.count == 2)
    await browser.deleteNotes([noteB])
    #expect(browser.rows.count == 1)
    #expect(browser.rows.first?.noteID == noteA)
}

@Test @MainActor func inspectorPreviewInfoAndAutoSaveThroughRealFFI() async throws {
    let dir = try temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: dir) }
    let client = try await openScheduled(dir)
    let deck = try await client.createDeck(named: "Inspect")
    let note = try await addBasic(client, deck: deck.id, front: "食べる", back: "to eat")
    let cardID = try #require(note.cardIds.first)

    // Render preview before answering.
    let rendered = try await client.renderCard(cardID: cardID)
    #expect(rendered.questionHTML.contains("食べる"))
    #expect(rendered.answerHTML.contains("to eat"))

    // Answer once, then inspect cardDetail + revlog.
    _ = try await client.answer(card: cardID, rating: .good, timeTakenMs: 1_500)
    let detail = try await client.cardDetail(cardID: cardID)
    #expect(detail.deckName == "Inspect")
    #expect(detail.revlog.count == 1)
    #expect(detail.revlog[0].ratingLabel == "Good")

    // Auto-save edit updates the note and preview reflects the new text.
    let editor = NoteEditorViewModel(target: .existing(note.id), client: client)
    await editor.load()
    editor.fields[1].value = "to eat (ichidan)"
    await editor.flushAutoSave()
    let updatedPreview = try await client.renderCard(cardID: cardID)
    #expect(updatedPreview.answerHTML.contains("ichidan"))
}

@Test @MainActor func duplicateCheckAndMediaAttachmentThroughRealFFI() async throws {
    let dir = try temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: dir) }
    let client = try await openScheduled(dir)
    let deck = try await client.createDeck(named: "Mining")
    _ = try await addBasic(client, deck: deck.id, front: "飲む", back: "to drink")

    let editor = NoteEditorViewModel(target: .new(notetypeID: nil, deckID: deck.id), client: client) { _, _, _, _ in 0 }
    await editor.load()
    editor.fields[0].value = "飲む"
    await editor.checkDuplicateNow()
    #expect(editor.duplicateWarning != nil)

    editor.fields[0].value = "走る"
    await editor.checkDuplicateNow()
    #expect(editor.duplicateWarning == nil)

    let payload = Data([0x89, 0x50, 0x4E, 0x47])
    let markup = try await editor.attachMedia(filename: "run.png", data: payload)
    #expect(markup == "<img src=\"run.png\">")
    #expect(try await client.mediaData(named: "run.png") == payload)
}

@Test @MainActor func tagManagerRenameMergeDeleteThroughRealFFI() async throws {
    let dir = try temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: dir) }
    let client = try await openScheduled(dir)
    let deck = try await client.createDeck(named: "Mining")
    let a = try await addBasic(client, deck: deck.id, front: "飲む", back: "to drink")
    let b = try await addBasic(client, deck: deck.id, front: "走る", back: "to run")
    try await client.addTags(noteIDs: [a.id], tags: ["jp::verb"])
    try await client.addTags(noteIDs: [b.id], tags: ["verbs"])

    let model = TagManagerModel(client: client)
    await model.load()
    #expect(model.tags.map(\.name) == ["jp", "jp::verb", "swift", "verbs"])
    #expect(model.tags.map(\.noteCount) == [1, 1, 2, 1])
    #expect(model.tags[1].leaf == "verb" && model.tags[1].depth == 1)

    let verbs = try #require(model.tags.first { $0.name == "verbs" })
    #expect(model.merges(verbs, into: "jp::verb"))
    #expect(await model.rename(verbs, to: "jp::verb"))
    #expect(model.lastResult == "Renamed on 1 note")
    #expect(model.tags.map(\.name) == ["jp", "jp::verb", "swift"])
    #expect(model.tags.first { $0.name == "jp::verb" }?.noteCount == 2)

    let jp = try #require(model.tags.first { $0.name == "jp" })
    #expect(await model.delete([jp]))
    #expect(model.lastResult == "Removed from 2 notes")
    #expect(model.tags.map(\.name) == ["swift"])
    #expect(try await client.note(id: b.id).tags == ["swift"])

    model.filter = "SW"
    #expect(model.shown.map(\.name) == ["swift"])
    #expect(!(await model.rename(model.tags[0], to: "a b")))
    #expect(model.lastError?.hasSuffix("replacement name can not contain a space") == true)
}


@Test @MainActor func emptyCardsAndDuplicatesThroughRealFFI() async throws {
    let dir = try temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: dir) }
    let client = try await openScheduled(dir)
    let deck = try await client.createDeck(named: "Mining")
    let cloze = try #require(try await client.notetypes().first { $0.name == "Cloze" })
    let note = try await client.collection.addNote(input: NewNoteInput(
        deckId: deck.id, notetypeId: cloze.id, fields: ["{{c1::犬}} and {{c2::猫}}", ""], tags: [], allowDuplicate: false
    ))
    try await client.updateNoteFields(noteID: note.id, fields: ["Text": "{{c2::猫}} only"])

    let empty = EmptyCardsModel(client: client)
    await empty.load()
    #expect(empty.notes.map(\.cardNames) == [["Cloze 1"]])
    #expect(empty.notes.first?.sortField == "{{c2::猫}} only")
    #expect(empty.cardsToRemove == 1)
    #expect(await empty.remove())
    #expect(empty.lastResult == "Removed 1 card")
    #expect(empty.notes.isEmpty)
    #expect(try await client.collection.findCards(query: "nid:\(note.id)").count == 1)

    let first = try await addBasic(client, deck: deck.id, front: "飲む", back: "to drink")
    let second = try await client.collection.addNote(input: NewNoteInput(
        deckId: deck.id, notetypeId: first.notetypeId, fields: ["<b>飲む</b>", "drink"], tags: [], allowDuplicate: true
    ))
    let duplicates = DuplicatesModel(client: client)
    await duplicates.load()
    duplicates.selectNotetype(first.notetypeId)
    #expect(duplicates.fields.first?.name == "Front")
    await duplicates.search()
    #expect(duplicates.groups.map { $0.map(\.id) } == [[first.id, second.id]])
    #expect(duplicates.groups.first?.map(\.preview) == ["飲む", "飲む"])
    #expect(await duplicates.tagDuplicates())
    #expect(try await client.note(id: second.id).tags == ["duplicate"])
    let keep = try #require(duplicates.groups.first?.first)
    #expect(await duplicates.keep(keep))
    #expect(duplicates.groups.isEmpty)
    await #expect(throws: MataCoreError.self) { try await client.note(id: second.id) }
}


@Test @MainActor func cardTemplateEditorThroughRealFFI() async throws {
    let dir = try temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: dir) }
    let client = try await openScheduled(dir)
    let deck = try await client.createDeck(named: "Mining")
    let note = try await addBasic(client, deck: deck.id, front: "飲む", back: "to drink")
    let model = NotetypeTemplatesModel(notetypeID: note.notetypeId, client: client)
    await model.load()
    #expect(model.name == "Basic")
    #expect(model.templates.map(\.name) == ["Card 1"])

    let front = TemplateSpec(name: "Recognition", qfmt: "Q: {{Front}}", afmt: "{{FrontSide}}<hr id=answer>{{Back}}")
    #expect(await model.save(front, at: 0))
    #expect(await model.saveCSS(".card { color: teal; }"))
    let card = try #require(try await client.collection.findCards(query: "nid:\(note.id)").first)
    let shown = try await client.collection.renderCard(cardId: card)
    #expect(shown.questionHtml.contains("Q: 飲む"))
    #expect(shown.templateName == "Recognition")
    #expect(shown.css.contains("teal"))

    #expect(await model.addTemplate())
    #expect(model.templates.map(\.name) == ["Recognition", "Card 2"])
    #expect(try await client.collection.findCards(query: "nid:\(note.id)").count == 2)
    #expect(await model.removeTemplate(at: 0))
    #expect(model.templates.map(\.name) == ["Card 2"])
    #expect(try await client.collection.findCards(query: "nid:\(note.id)").count == 1)
    #expect(!(await model.removeTemplate(at: 0)))
    #expect(model.lastError != nil)

    #expect(await model.rename(to: "Vocab"))
    #expect(try await client.notetypes().contains { $0.name == "Vocab" })
    let copy = try #require(await model.clone(named: "Vocab copy"))
    #expect(copy.templates.map(\.name) == ["Card 2"])
    #expect(try await client.notetypeCSS(copy.id) == ".card { color: teal; }")
    #expect(await model.delete())
    #expect(model.deleted == DeleteNotesResult(deletedNotes: 1, deletedCards: 1))
    let names = try await client.notetypes().map(\.name)
    #expect(names.contains("Vocab copy") && !names.contains("Vocab"))
    await #expect(throws: MataCoreError.self) { try await client.note(id: note.id) }
}


@Test @MainActor func changeNotetypeThroughRealFFI() async throws {
    let dir = try temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: dir) }
    let client = try await openScheduled(dir)
    let deck = try await client.createDeck(named: "Mining")
    let note = try await addBasic(client, deck: deck.id, front: "飲む", back: "to drink")
    let reversed = try #require(try await client.notetypes().first { $0.name == "Basic (and reversed card)" })

    let model = ChangeNotetypeModel(noteIDs: [note.id], client: client)
    await model.load()
    #expect(model.old?.name == "Basic")
    await model.choose(reversed.id)
    #expect(model.map == NotetypeChangeMap(fields: [0, 1], templates: [0, nil]))
    #expect(await model.apply())
    #expect(model.result == ChangeNotetypeResult(changedNotes: 1, removedCards: 0, addedCards: 1))

    // The browser shows the note's cards under the new notetype, the reverse one included.
    let browser = BrowserViewModel(client: client)
    browser.query = "nid:\(note.id)"
    await browser.search()
    #expect(browser.rows.count == 2)
    #expect(browser.rows.allSatisfy { $0.notetypeName == "Basic (and reversed card)" })

    // Back to Basic keeping only the reverse card, with the fields swapped.
    let back = ChangeNotetypeModel(noteIDs: [note.id], client: client)
    await back.load()
    let basic = try #require(back.notetypes.first { $0.name == "Basic" })
    await back.choose(basic.id)
    back.setTemplate(0, from: 1)
    back.setField(0, from: 1)
    back.setField(1, from: 0)
    #expect(back.droppedTemplates == ["Card 1"])
    #expect(await back.apply())
    #expect(back.result?.removedCards == 1)
    await browser.search()
    #expect(browser.rows.count == 1)
    #expect(browser.rows.first?.notetypeName == "Basic")
    #expect(browser.rows.first?.sortField == "to drink")
    #expect(try await client.note(id: note.id).fields == ["to drink", "飲む"])
}
