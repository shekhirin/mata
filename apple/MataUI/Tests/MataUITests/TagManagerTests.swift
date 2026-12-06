import Foundation
import Testing
@testable import MataUI

@MainActor
@Suite struct TagManagerTests {
    func client() -> FakeMataCoreClient {
        let basic = Notetype(
            id: 7, name: "Basic", fields: ["Front", "Back"],
            templates: [TemplateSpec(name: "Card 1", qfmt: "{{Front}}", afmt: "{{Back}}")]
        )
        let deck = DeckSummary(id: 1, name: "Default", newCount: 0, learnCount: 0, reviewCount: 0)
        return FakeMataCoreClient(
            decks: [deck], notetypes: [basic], cards: [],
            notes: [
                Note(id: 100, notetypeID: 7, fields: ["犬", "dog"], tags: ["jp::noun", "n5"]),
                Note(id: 101, notetypeID: 7, fields: ["走る", "run"], tags: ["jp::verb"]),
            ]
        )
    }

    @Test func listsParentsWithCountsAndRenamesNestedTags() async throws {
        let fake = client()
        let model = TagManagerModel(client: fake)
        await model.load()
        #expect(model.tags.map(\.name) == ["jp", "jp::noun", "jp::verb", "n5"])
        #expect(model.tags.map(\.noteCount) == [2, 1, 1, 1])

        let jp = try #require(model.tags.first)
        #expect(!model.merges(jp, into: "ja"))
        #expect(model.merges(jp, into: "N5"))
        #expect(await model.rename(jp, to: "ja"))
        #expect(model.lastResult == "Renamed on 2 notes")
        #expect(model.tags.map(\.name) == ["ja", "ja::noun", "ja::verb", "n5"])
        #expect(try await fake.note(id: 101).tags == ["ja::verb"])

        model.filter = "verb"
        #expect(model.shown.map(\.name) == ["ja::verb"])
    }

    @Test func deleteRemovesTagFromNotesAndRejectsSpaces() async throws {
        let fake = client()
        let model = TagManagerModel(client: fake)
        await model.load()
        let n5 = try #require(model.tags.last)
        #expect(await model.delete([n5]))
        #expect(model.lastResult == "Removed from 1 note")
        #expect(!model.tags.contains { $0.name == "n5" })
        #expect(!(await model.rename(n5, to: "a b")))
        #expect(model.lastError == "replacement name can not contain a space")
    }
}
