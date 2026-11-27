import Foundation
import MataCore
import MataUI
import Testing

@testable import MataCoreFFIClient

private func temporaryDirectory() throws -> URL {
    let url = FileManager.default.temporaryDirectory
        .appending(path: "mata-client-tests-\(UUID().uuidString)", directoryHint: .isDirectory)
    try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
    return url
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
    let client = try await MataCoreFFIClient.open(directory: dir, timeZone: TimeZone(secondsFromGMT: 0)!)
    #expect(await client.scheduler == .fsrs, "FSRS until a model is installed")

    let deck = try await client.createDeck(named: "Japanese::Vocab")
    let note = try await addBasic(client, deck: deck.id, front: "<b>水</b>", back: "water")
    let decks = try await client.decks()
    #expect(decks.first { $0.name == "Japanese" }?.newCount == 1)

    let core: any MataCoreClient = client
    let card = try #require(try await core.nextCard(in: deck.id))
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
    #expect(try await core.nextCard(in: deck.id) == nil)

    let undo = try await core.undoLastReview()
    #expect(undo.restoredCardID == card.id)
    #expect(undo.removedRevlogID == easy.revlogID)
    #expect(try await core.nextCard(in: deck.id)?.id == card.id)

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

@Test func errorsMapToMataCoreError() async throws {
    let dir = try temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: dir) }
    let client = try await MataCoreFFIClient.open(directory: dir)
    let core: any MataCoreClient = client
    await #expect(throws: MataCoreError.nothingToUndo) { try await core.undoLastReview() }
    await #expect(throws: MataCoreError.self) { try await core.note(id: 42) }

    await client.setScheduler(.rwkvInstant)
    await #expect(throws: MataCoreError.self) { try await core.nextCard(in: 1) }

    // Syncing before login fails without touching the network.
    var failed = false
    do {
        for try await _ in core.sync() {}
    } catch let error as MataCoreError {
        if case .sync = error { failed = true }
    }
    #expect(failed)
}

@Test func intervalLabels() {
    #expect(IntervalLabel.format(seconds: 60) == "1m")
    #expect(IntervalLabel.format(seconds: 330) == "6m")
    #expect(IntervalLabel.format(seconds: 4 * 86_400) == "4d")
    #expect(IntervalLabel.format(seconds: 45 * 86_400) == "1.5mo")
    #expect(IntervalLabel.format(seconds: 730 * 86_400) == "2y")
}

@Test func renderingChoicesPersistAndPreviewRealCards() async throws {
    let dir = try temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: dir) }
    let key: TemplateKey
    let custom: MataUI.TemplateRendering
    do {
        let client = try await MataCoreFFIClient.open(directory: dir, timeZone: TimeZone(secondsFromGMT: 0)!)
        let basic = try #require(try await client.notetypes().first { $0.name == "Basic" })
        #expect(basic.fieldIDs.allSatisfy { $0 != nil }, "stock notetypes carry Anki field ids")
        key = TemplateKey(notetypeID: basic.id, templateIndex: 0)
        #expect(try await client.sampleCard(for: key) == nil)

        let deck = try await client.createDeck(named: "Vocab")
        _ = try await addBasic(client, deck: deck.id, front: "水", back: "water")
        let sample = try #require(try await client.sampleCard(for: key))
        #expect(sample.fields == ["水", "water"])

        custom = .native(.starter(for: basic, templateIndex: 0))
        try await client.setTemplateRendering(custom, for: key)
        await #expect(throws: MataCoreError.self) {
            try await client.setTemplateRendering(.web, for: TemplateKey(notetypeID: basic.id, templateIndex: 1))
        }
    }
    let reopened = try await MataCoreFFIClient.open(directory: dir, timeZone: TimeZone(secondsFromGMT: 0)!)
    #expect(try await reopened.templateRenderings() == [key: custom])
    try await reopened.setTemplateRendering(nil, for: key)
    #expect(try await reopened.templateRenderings().isEmpty)
}
