import Foundation
import Testing

@testable import MataCore

private func temporaryDirectory() throws -> URL {
    let url = FileManager.default.temporaryDirectory
        .appending(path: "mata-core-tests-\(UUID().uuidString)", directoryHint: .isDirectory)
    try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
    return url
}

/// The synthetic model `scripts/build-xcframework.sh` writes: Mata schedules only with one.
let testModel = URL(filePath: #filePath)
    .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
    .deletingLastPathComponent().deletingLastPathComponent()
    .appending(path: "output/ffi/test-model", directoryHint: .isDirectory)

private func basicNotetypeId(_ collection: MataCollection) async throws -> Int64 {
    let basic = try await collection.notetypes().first { $0.name == "Basic" }
    return try #require(basic).id
}

@Test func versionsMatchTheRustCore() {
    let versions = mataVersions()
    #expect(versions.ankiSchema == 18)
    #expect(versions.ankiSyncProtocol == 11)
    #expect(versions.ankiconnectApi == 6)
}

@Test func addRenderReviewUndo() async throws {
    let dir = try temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: dir) }
    let collection = try MataCollection.open(directory: dir)
    _ = try await collection.loadModel(bundleDir: testModel.path(percentEncoded: false), precision: .f32)

    let deck = try await collection.createDeck(name: "Japanese::Vocab")
    let note = try await collection.addNote(input: NewNoteInput(
        deckId: deck,
        notetypeId: try await basicNotetypeId(collection),
        fields: ["食べる", "to eat"],
        tags: ["swift"],
        allowDuplicate: false
    ))
    let cardId = try #require(note.cardIds.first)

    let rendered = try await collection.renderCard(cardId: cardId)
    #expect(rendered.questionHtml == "食べる")
    #expect(rendered.answerHtml.contains("to eat"))
    #expect(rendered.fields.map(\.name) == ["Front", "Back"])

    let session = try await collection.reviewSession(deckId: deck)
    let queue = try await session.queue(limit: 10)
    #expect(queue.map(\.cardId) == [cardId])
    #expect(queue.first?.kind == .new)
    // Default deck options: learning steps 1m 10m.
    let preview = try await session.preview(cardId: cardId)
    #expect(preview.againSecs == 60)
    #expect(preview.goodSecs == 600)
    let step = try await session.answer(cardId: cardId, rating: .good, answerTimeMs: 2_500)
    #expect(step.intervalSecs == preview.goodSecs)
    #expect(step.queue == .learning)
    #expect(try #require(try await collection.card(cardId: cardId)).kind == .learning)

    let easy = try await session.answer(cardId: cardId, rating: .easy, answerTimeMs: 1_000)
    #expect(easy.queue == .review)

    let undo = try await session.undo()
    #expect(undo.removedRevlogId == easy.revlogId)
    #expect(undo.card.kind == .learning)
}

@Test func rwkvNeedsAModelAndSyncNeedsTLSTransport() async throws {
    let dir = try temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: dir) }
    let collection = try MataCollection.open(directory: dir)
    await #expect {
        _ = try await collection.reviewSession(deckId: 1)
    } throws: { error in
        if case MataFfiError.InvalidInput = error { return true }
        return false
    }
    #expect(try await collection.model() == nil)
    // Without an app transport, HTTPS is refused instead of attempted.
    await #expect {
        _ = try await syncLogin(
            endpoint: "https://sync.ankiweb.net/", username: "u", password: "p", transport: nil
        )
    } throws: { error in
        if case MataFfiError.Unsupported = error { return true }
        return false
    }
}

@Test func errorsAreTyped() async throws {
    let dir = try temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: dir) }
    let collection = try MataCollection.open(directory: dir)
    await #expect {
        _ = try await collection.renderCard(cardId: 42)
    } throws: { error in
        if case MataFfiError.NotFound = error { return true }
        return false
    }
}

private struct AnkiConnectReply: Decodable {
    let result: Int?
    let error: String?
}

@Test func ankiConnectServesYomitanRequests() async throws {
    let dir = try temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: dir) }
    let collection = try MataCollection.open(directory: dir)
    let server = try collection.startAnkiConnect(
        settings: AnkiConnectSettings(bindAddress: "127.0.0.1:0", apiKey: nil, allowedOrigins: []),
        gui: nil
    )
    let url = try #require(URL(string: "http://\(server.boundAddress())/"))

    var request = URLRequest(url: url)
    request.httpMethod = "POST"
    request.httpBody = Data(#"{"action":"version","version":6}"#.utf8)
    let (data, response) = try await URLSession.shared.data(for: request)
    #expect((response as? HTTPURLResponse)?.statusCode == 200)
    let reply = try JSONDecoder().decode(AnkiConnectReply.self, from: data)
    #expect(reply.result == 6)
    #expect(reply.error == nil)

    request.httpBody = Data(#"""
    {"action":"addNote","version":6,"params":{"note":{"deckName":"Default","modelName":"Basic","fields":{"Front":"犬","Back":"dog"}}}}
    """#.utf8)
    _ = try await URLSession.shared.data(for: request)
    #expect(try await collection.findNotes(query: "犬").count == 1)

    try await server.stop()
    #expect(!server.isRunning())
}
