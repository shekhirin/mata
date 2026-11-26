import Foundation
import Testing
@testable import MataUI

@MainActor
@Suite struct NoteEditorTests {
    func makeClient() -> FakeMataCoreClient {
        FakeMataCoreClient(
            decks: [
                DeckSummary(id: 1, name: "Default", newCount: 0, learnCount: 0, reviewCount: 0),
                DeckSummary(id: 2, name: "Mining", newCount: 0, learnCount: 0, reviewCount: 0),
            ],
            notetypes: [Fixtures.basic, Fixtures.lapis],
            cards: [],
            notes: [Note(id: 10, notetypeID: Fixtures.basic.id, fields: ["猫", "cat"], tags: ["animal"])]
        )
    }

    @Test func editsFieldsAndTagsOfExistingNote() async throws {
        let client = makeClient()
        let model = NoteEditorViewModel(target: .existing(10), client: client)
        await model.load()
        #expect(model.phase == .editing)
        #expect(model.fields.map(\.name) == Fixtures.basic.fields)
        #expect(model.fields.map(\.value) == ["猫", "cat"])
        #expect(!model.hasChanges)

        model.fields[1].value = "cat (animal)"
        model.tagsText = "animal  n5 n5"
        #expect(model.hasChanges)
        await model.save()
        #expect(model.phase == .saved(10))

        let note = try await client.note(id: 10)
        #expect(note.fields == ["猫", "cat (animal)"])
        #expect(note.tags == ["animal", "n5"])

        let reload = NoteEditorViewModel(target: .existing(10), client: client)
        await reload.load()
        reload.tagsText = "n5"
        await reload.save()
        #expect(try await client.note(id: 10).tags == ["n5"])
    }

    @Test func emptyFirstFieldCannotBeSaved() async {
        let model = NoteEditorViewModel(target: .existing(10), client: makeClient())
        await model.load()
        model.fields[0].value = "  \n"
        #expect(!model.canSave)
    }

    @Test func addsNewNoteThroughInjectedAdder() async {
        let added = AddedNotes()
        let model = NoteEditorViewModel(target: .new(notetypeID: nil, deckID: 2), client: makeClient()) { nt, deck, fields, tags in
            await added.append((nt, deck, fields, tags))
            return 99
        }
        await model.load()
        // Defaults to Basic, keeps the requested deck.
        #expect(model.currentNotetype?.name == "Basic")
        #expect(model.deckID == 2)
        #expect(!model.canSave)

        model.fields[0].value = "山"
        model.fields[1].value = "mountain"
        model.tagsText = "mining"
        await model.save()
        #expect(model.phase == .saved(99))
        let calls = await added.calls
        #expect(calls.count == 1)
        #expect(calls.first?.1 == 2)
        #expect(calls.first?.2 == ["山", "mountain"])
        #expect(calls.first?.3 == ["mining"])

        // The next note keeps notetype, deck and tags but clears fields.
        model.startAnother()
        #expect(model.fields.map(\.value) == ["", ""])
        #expect(model.tagsText == "mining")
        #expect(model.deckID == 2)
    }

    @Test func switchingNotetypeKeepsSameNamedFields() async {
        let model = NoteEditorViewModel(target: .new(notetypeID: Fixtures.basic.id, deckID: nil), client: makeClient()) { _, _, _, _ in 1 }
        await model.load()
        #expect(model.deckID == 1)
        model.fields[0].value = "x"
        model.selectNotetype(Fixtures.lapis.id)
        #expect(model.fields.map(\.name) == Fixtures.lapis.fields)
        #expect(model.fields.allSatisfy { $0.value.isEmpty })
    }

    @Test func newNoteWithoutAdderCannotSave() async {
        let model = NoteEditorViewModel(target: .new(notetypeID: nil, deckID: nil), client: makeClient())
        await model.load()
        model.fields[0].value = "x"
        #expect(!model.canSave)
    }

    @Test func tagParsingDedupesAndSplitsOnWhitespace() {
        #expect(NoteEditorViewModel.parseTags(" a  b\ta a\n c ") == ["a", "b", "c"])
    }
}

actor AddedNotes {
    var calls: [(NotetypeID, DeckID, [String], [String])] = []
    func append(_ call: (NotetypeID, DeckID, [String], [String])) { calls.append(call) }
}
