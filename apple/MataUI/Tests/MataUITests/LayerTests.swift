import Foundation
import Testing
@testable import MataUI

@MainActor
@Suite struct LayerTests {
    let basic = Notetype(
        id: 7, name: "Basic", fields: ["Front", "Back"],
        templates: [TemplateSpec(name: "Card 1", qfmt: "{{Front}}", afmt: "{{Back}}")]
    )

    func client() -> FakeMataCoreClient {
        let deck = DeckSummary(id: 1, name: "Default", newCount: 0, learnCount: 0, reviewCount: 0)
        let cards = [
            StudyCard(id: 10, noteID: 100, deckID: 1, ord: 0, notetype: basic, fields: ["犬", "dog"], questionHTML: "犬", answerHTML: "dog"),
            StudyCard(id: 11, noteID: 101, deckID: 1, ord: 0, notetype: basic, fields: ["猫", "cat"], questionHTML: "猫", answerHTML: "cat"),
        ]
        return FakeMataCoreClient(
            decks: [deck], notetypes: [basic], cards: cards,
            notes: [
                Note(id: 100, notetypeID: basic.id, fields: ["犬", "dog"], tags: []),
                Note(id: 101, notetypeID: basic.id, fields: ["猫", "cat"], tags: []),
            ]
        )
    }

    // MARK: Diff

    @Test func diffMarksOnlyTheChangedWords() {
        let diff = FieldDiff.compare(ord: 0, name: "Back", old: "a big dog", new: "a small dog")
        #expect(diff.runs == [.same("a "), .removed("big "), .added("small "), .same("dog")])
        #expect(diff.changed)
        #expect(!FieldDiff.compare(ord: 0, name: "Back", old: "<b>same</b>", new: "same").changed, "markup alone is no change")
        #expect(FieldDiff.compare(ord: 0, name: "Back", old: "", new: "new").runs == [.added("new")])
    }

    // MARK: History

    @Test func historyListsNewestFirstAndRestores() async throws {
        let fake = client()
        try await fake.updateNoteFields(noteID: 100, fields: ["Back": "a dog"])
        try await fake.updateNoteFields(noteID: 100, fields: ["Back": "the dog"])
        let model = NoteHistoryModel(noteID: 100, client: fake)
        await model.load()
        #expect(model.revisions.map { $0.fields[1] } == ["a dog", "dog"])
        let oldest = try #require(model.revisions.last)
        #expect(model.diff(oldest).map(\.changed) == [false, true])
        #expect(model.differs(oldest))

        #expect(await model.restore(oldest))
        #expect(model.current?.fields == ["犬", "dog"])
        #expect(model.revisions.first?.fields[1] == "the dog", "what restoring replaced joins the history")
    }

    @Test func deletedNotesComeBackIntoTheChosenDeck() async throws {
        let fake = client()
        _ = try await fake.createDeck(named: "Rescued")
        try await fake.deleteNote(101)
        let model = DeletedNotesModel(client: fake)
        await model.load()
        let deleted = try #require(model.notes.first)
        #expect(model.preview(deleted) == "猫")
        #expect(model.canUndelete(deleted))
        let rescued = try #require(model.decks.first { $0.name == "Rescued" })
        let id = try #require(await model.undelete(deleted, into: rescued.id))
        #expect(try await fake.note(id: id).fields == ["猫", "cat"])
        #expect(model.notes.isEmpty)
        #expect(model.restoredCount == 1)
    }

    // MARK: Conflicts

    @Test func conflictsBadgeAndTakeTheLostValueBack() async throws {
        let fake = client()
        let lost = SyncConflict(
            id: 1, subject: .noteField(ord: 1), noteID: 100, keptLocal: false,
            current: .field("dog"), lost: .field("hound"), modified: Date(timeIntervalSince1970: 0), restorable: true
        )
        let schedule = SyncConflict(
            id: 2, subject: .cardSchedule, noteID: 100, cardID: 10, keptLocal: true,
            current: .schedule(due: 3, intervalDays: 3, reps: 2, lapses: 0),
            lost: .schedule(due: 1, intervalDays: 1, reps: 1, lapses: 0),
            modified: Date(timeIntervalSince1970: 0), restorable: false
        )
        await fake.setConflicts([lost, schedule])
        let layer = LayerModel()
        await layer.refresh(fake)
        #expect(layer.conflicts.count == 2)
        #expect(layer.conflicts.title(lost) == "Back")
        #expect(layer.conflicts.preview(lost) == "犬")
        #expect(layer.conflicts.title(schedule) == "Schedule")

        await layer.conflicts.takeLost(lost, client: fake)
        #expect(try await fake.note(id: 100).fields == ["犬", "hound"])
        #expect(layer.conflicts.count == 1)

        await layer.conflicts.takeLost(schedule, client: fake)
        #expect(layer.conflicts.lastError != nil, "a lost schedule cannot come back")
        await layer.conflicts.dismiss(schedule, client: fake)
        #expect(layer.conflicts.count == 0)
        #expect(ConflictSideRow.describe(.field("<b>x</b>")) == "x")
        #expect(ConflictSideRow.describe(.visibility(.suspended)) == "Suspended")
    }

    // MARK: Fields

    @Test func fieldEditorAddsRenamesMovesRetypesAndRemoves() async throws {
        let fake = client()
        let model = NotetypeFieldsModel(notetypeID: basic.id, client: fake)
        await model.load()
        #expect(model.fields.map(\.name) == ["Front", "Back"])

        await model.add("Reading")
        #expect(model.fields.map(\.name) == ["Front", "Back", "Reading"])
        #expect(try await fake.note(id: 100).fields == ["犬", "dog", ""])
        let reading = try #require(model.fields.last)
        await model.setKind(.furigana, of: reading)
        #expect(model.fields.last?.content == .single(.furigana))
        await model.rename(reading, to: "Kana")
        await model.move(from: IndexSet(integer: 2), to: 1)
        #expect(model.fields.map(\.name) == ["Front", "Kana", "Back"])
        #expect(try await fake.note(id: 100).fields == ["犬", "", "dog"])
        #expect(model.edits == 3, "kinds are not schema edits")

        await model.add("Kana")
        #expect(model.lastError != nil, "names are unique")
        let front = try #require(model.fields.first)
        await model.remove(front)
        #expect(model.lastError != nil, "a template uses Front")
        let kana = try #require(model.fields.first { $0.name == "Kana" })
        await model.remove(kana)
        #expect(model.fields.map(\.name) == ["Front", "Back"])
        #expect(model.lastError == nil)
    }

    // MARK: Card types

    @Test func templateEditorSavesCardTypesStylingAndTheNotetype() async throws {
        let fake = client()
        let model = NotetypeTemplatesModel(notetypeID: basic.id, client: fake)
        await model.load()
        #expect(model.name == "Basic")
        #expect(model.templates.map(\.name) == ["Card 1"])

        #expect(await model.save(TemplateSpec(name: "Card 1", qfmt: "{{Front}}", afmt: "{{Back}}"), at: 0))
        #expect(model.edits == 0, "an unchanged card type is not saved")
        #expect(await model.save(TemplateSpec(name: "Recognition", qfmt: "Q {{Front}}", afmt: "{{Back}}"), at: 0))
        #expect(model.templates.first?.qfmt == "Q {{Front}}")
        #expect(await model.addTemplate())
        #expect(model.templates.map(\.name) == ["Recognition", "Card 2"])
        #expect(model.templates.last?.qfmt == "{{Back}}", "a new card type asks for another field")
        #expect(!(await model.save(TemplateSpec(name: "Recognition", qfmt: "{{Back}}", afmt: ""), at: 1)))
        #expect(model.lastError != nil, "card type names are unique")
        #expect(model.templates.last?.name == "Card 2", "a failed save keeps the stored version")
        #expect(await model.removeTemplate(at: 0))
        #expect(model.templates.map(\.name) == ["Card 2"])
        #expect(!(await model.removeTemplate(at: 0)), "the last card type stays")

        #expect(await model.saveCSS(".card { color: red }"))
        #expect(try await fake.notetypeCSS(basic.id) == ".card { color: red }")
        #expect(await model.rename(to: "Vocab"))
        #expect(model.name == "Vocab")
        let copy = try #require(await model.clone(named: "Vocab 2"))
        #expect(copy.templates == model.templates)
        #expect(await model.delete())
        #expect(model.deleted == DeleteNotesResult(deletedNotes: 2, deletedCards: 2))
        #expect(try await fake.notetypes().map(\.name) == ["Vocab 2"])
        let last = NotetypeTemplatesModel(notetypeID: copy.id, client: fake)
        #expect(!(await last.delete()), "the last notetype stays")
    }

    @Test func changeNotetypeMapsFieldsAndCardTypes() async throws {
        let fake = client()
        let target = try await fake.cloneNotetype(basic.id, named: "Vocab")
        _ = try await fake.addCardTemplate(TemplateSpec(name: "Recall", qfmt: "{{Back}}", afmt: "{{Front}}"), to: target.id)
        let model = ChangeNotetypeModel(noteIDs: [100, 101], client: fake)
        await model.load()
        #expect(model.old?.name == "Basic")
        #expect(model.target?.id == basic.id, "starts on the notes' own notetype")
        await model.choose(target.id)
        #expect(model.map == NotetypeChangeMap(fields: [0, 1], templates: [0, nil]))
        model.setTemplate(1, from: 0)
        #expect(model.map?.templates == [nil, 0], "an old card type goes to one new card type")
        #expect(model.droppedTemplates.isEmpty)
        model.setField(0, from: 1)
        model.setField(1, from: nil)
        #expect(model.droppedFields == ["Front"])
        #expect(await model.apply())
        #expect(model.result?.changedNotes == 2)
        let moved = try await fake.note(id: 100)
        #expect(moved.notetypeID == target.id)
        #expect(moved.fields == ["dog", ""])

        let mixed = ChangeNotetypeModel(noteIDs: [100, 101], client: fake)
        _ = try await fake.changeNotetype(
            of: [101], from: target.id, to: basic.id, map: NotetypeChangeMap(fields: [0, 1], templates: [0])
        )
        await mixed.load()
        #expect(mixed.map == nil)
        #expect(mixed.lastError?.contains("one note type") == true)
    }

    @Test func fieldSyncNoteFollowsTheServer() {
        #expect(NotetypeFieldsView.syncNote(.supported).contains("Mata sync server"))
        #expect(NotetypeFieldsView.syncNote(.unsupported).contains("full sync"))
    }

    // MARK: Links

    @Test func linksAddSearchAndRemove() async throws {
        let fake = client()
        let model = NoteLinksModel(noteID: 100, client: fake)
        model.query = ""
        await model.search()
        #expect(model.candidates.map(\.id) == [101], "the note itself is not a candidate")
        await model.link(to: 101, kind: .prerequisite)
        let link = try #require(model.links.first)
        #expect(link.outgoing && link.kind == .prerequisite && link.otherPreview == "猫")
        #expect(link.kind.label(outgoing: true) == "Learn after")

        let other = NoteLinksModel(noteID: 101, client: fake)
        await other.load()
        #expect(other.links.first?.outgoing == false)
        await model.remove(link)
        #expect(model.links.isEmpty)
    }

    // MARK: Retention

    @Test func retentionDefaultsToForeverAndPrunesOnRefresh() async throws {
        let fake = client()
        try await fake.updateNoteFields(noteID: 100, fields: ["Back": "a dog"])
        await fake.setNow(Date(timeIntervalSince1970: 1_700_000_000 + 40 * 86_400))
        let layer = LayerModel()
        await layer.refresh(fake)
        #expect(layer.retention == .forever)
        #expect(layer.lastPruned == 0)
        await layer.setRetention(.days(30), client: fake)
        #expect(layer.retention == .days(30))
        #expect(layer.lastPruned == 1)
        #expect(try await fake.noteHistory(100).isEmpty)
        await layer.setRetention(.days(0), client: fake)
        #expect(layer.problem != nil)
        #expect(layer.retention == .days(30))
        #expect(HistoryRetentionPicker.choices(including: .days(7)).last == .days(7))
    }
}
