import Foundation
import Testing
@testable import MataUI

/// The vocab view's fixed layout per side and option, as plain `CardBlock` data, over the
/// model the core serializes (the same fixture its contract test writes).
@Suite struct VocabBlocksTests {
    static func fixture() throws -> VocabNote {
        let url = URL(fileURLWithPath: #filePath).deletingLastPathComponent().appending(path: "Fixtures/vocab-note.json")
        return try VocabNote.decode(json: String(contentsOf: url, encoding: .utf8))
    }

    static let lapis = Notetype(id: 2, name: "Lapis", fields: ["Expression"], templates: [TemplateSpec(name: "Card", qfmt: "{{Expression}}", afmt: "")], vocabKind: "Lapis")

    func card(_ note: VocabNote) -> StudyCard {
        StudyCard(id: 1, noteID: 10, deckID: 1, ord: 0, notetype: Self.lapis, fields: ["読書"], questionHTML: "", answerHTML: "", vocab: note)
    }

    func children(_ note: VocabNote, _ side: CardSide, _ options: VocabDisplayOptions = VocabDisplayOptions()) -> [CardBlock] {
        guard case .column(.leading, .l, true, let children) = VocabBlocks.blocks(note, side: side, options: options) else {
            Issue.record("root must be the card column")
            return []
        }
        return children
    }

    func flattened(_ blocks: [CardBlock]) -> [CardBlock] {
        blocks.flatMap { block -> [CardBlock] in
            switch block {
            case .column(_, _, _, let c), .row(_, let c), .section(_, _, let c), .stage(let c), .quote(let c), .byline(let c): [block] + flattened(c)
            default: [block]
            }
        }
    }

    @Test func fixtureDecodesEveryModelType() throws {
        let note = try Self.fixture()
        #expect(note.kind == .click)
        #expect(note.word.furigana.map(\.reading) == ["どく", "しょ"])
        #expect(note.word.pitch.first?.drops == [1])
        let group = try #require(note.definitions.entries.first?.groups.first)
        #expect(group.partsOfSpeech.map(\.label) == ["noun"])
        #expect(group.restrictions == ["読書"])
        let sense = try #require(group.senses.first)
        #expect(sense.glosses == ["reading", "book reading"])
        #expect(sense.tags.first?.code == "uk")
        #expect(sense.info.first?.label == "Note")
        #expect(sense.references.map(\.kind) == [.seeAlso, .antonym])
        #expect(sense.examples.first?.japanese.contains { $0.target && $0.base == "読書" } == true)
        #expect(note.definitions.entries.first?.forms.first?.status == "high priority form")
        #expect(note.definitions.entries.first?.attribution.map(\.label) == ["JMdict", "Tatoeba"])
        #expect(note.frequency?.rank == 2336)
        #expect(note.source?.kind == .video)
        #expect(note.sentence?.audio == ["s.mp3"])
    }

    /// The stage with nothing hidden: what the answer side must draw in the same place.
    func revealed(_ block: CardBlock) -> CardBlock {
        switch block {
        case .ruby(let runs, let font, _, _): .ruby(runs, font, hideTarget: false, hideReadings: false)
        case .stage(let c): .stage(c.map(revealed))
        default: block
        }
    }

    @Test func clickCardBlanksTheWordUntilTheAnswer() throws {
        let note = try Self.fixture()
        let question = children(note, .question)
        guard question.count == 1, case .stage(let prompt) = question[0],
              case .ruby(_, .sentence, hideTarget: true, hideReadings: true)? = prompt.first else {
            Issue.record("click question is the staged sentence with its target and readings hidden, got \(question)")
            return
        }

        let answer = children(note, .answer)
        // Nothing on the stage moves: the answer only reveals what the question reserved.
        #expect(answer.first == revealed(question[0]))
        #expect(answer.dropFirst().first == .ruby(note.word.furigana, .headword, hideTarget: false, hideReadings: false))
        #expect(answer.contains { if case .byline = $0 { true } else { false } }, "pitch, audio and frequency byline")
        #expect(answer.contains(.divider))
    }

    @Test func everyStyleKeepsTheStageOnReveal() throws {
        var note = try Self.fixture()
        for kind in [VocabCardKind.word, .wordAndSentence, .sentence, .click, .audio] {
            note.kind = kind
            let question = children(note, .question)
            #expect(question.count == 1, "the question is the stage alone")
            #expect(children(note, .answer).first == question.first.map(revealed), "\(kind)")
        }
    }

    @Test func optionsHideParts() throws {
        var note = try Self.fixture()
        var options = VocabDisplayOptions()
        options.pitch = false
        options.frequency = false
        options.cardStyles = false
        // Without card styles every card tests the word; its reading is laid out but hidden.
        #expect(children(note, .question, options) == [.stage([.ruby(note.word.furigana, .display, hideTarget: false, hideReadings: true)])])

        note.kind = .word
        let short = flattened(children(note, .answer, options))
        #expect(!short.contains { if case .pitch = $0 { true } else { false } })
        // With no summary the first sense is the answer, so it leads.
        #expect(short.contains(.sense(number: 1, "reading; book reading", lead: true)))
        #expect(!short.contains { if case .sense(_, _, lead: true) = $0 { $0 != .sense(number: 1, "reading; book reading", lead: true) } else { false } })
        #expect(!short.contains(.text("Note: formal", .caption, .secondary, .leading)))

        options.fullDefinitions = true
        let full = flattened(children(note, .answer, options))
        #expect(full.contains(.text("Note: formal", .caption, .secondary, .leading)))
        #expect(full.contains(.text("→ 本 book", .caption, .secondary, .leading)))
        #expect(full.contains(.text("I read on holidays.", .caption, .secondary, .leading)))
    }

    @Test func registryPicksTheVocabView() throws {
        let note = try Self.fixture()
        let registry = CardRendererRegistry()
        #expect(registry.renderer(for: card(note)) == .vocab(note))
        #expect(CardRendererRegistry(htmlNotetypes: [Self.lapis.id]).renderer(for: card(note)) == .web(.chosen))
        var empty = note
        empty.word.text = ""
        #expect(registry.renderer(for: card(empty)) == .web(.unreadable))
        #expect(registry.nativeViewName(for: Self.lapis) == "Lapis")
    }

    @Test func pitchContoursKeepTheParticle() {
        let heiban = PitchAccent(contour: VocabPitch(morae: ["わ", "た", "し"], high: [false, true, true], drops: []))
        #expect(heiban.pattern == [false, true, true, true])
        let odaka = PitchAccent(contour: VocabPitch(morae: ["は", "な"], high: [false, true], drops: [2]))
        #expect(odaka.pattern == [false, true, false])
        #expect(odaka.downstep == 2)
    }

    @Test func frequencyBands() {
        #expect(FrequencyBand(rank: "136") == .essential)
        #expect(FrequencyBand(rank: "2336") == .common)
        #expect(FrequencyBand(rank: "6878") == .frequent)
        #expect(FrequencyBand(rank: "20000") == .uncommon)
        #expect(FrequencyBand(rank: "50000") == .rare)
        // Ranks that are not plain numbers show as written.
        #expect(FrequencyBand(rank: "★3") == nil)
    }

    @Test func optionsSurviveStorageAndAddedKeys() throws {
        var options = VocabDisplayOptions()
        options.fullDefinitions = true
        #expect(VocabDisplayOptions(rawValue: options.rawValue) == options)
        // Options saved before a key existed decode with that key's default.
        #expect(VocabDisplayOptions(rawValue: #"{"pitch":false}"#)?.cardStyles == true)
    }
}

@Suite struct CardBlocksTests {
    let registry = CardRendererRegistry()

    func children(_ card: StudyCard, _ side: CardSide) throws -> [CardBlock] {
        guard case .column(.center, .l, false, let children) = try #require(registry.renderer(for: card).blocks(for: card, side: side)) else {
            Issue.record("root must be the card column")
            return []
        }
        return children
    }

    @Test func basicAndCloze() throws {
        let basic = Fixtures.card(Fixtures.basic, ["猫 [sound:n.mp3]", "cat"])
        #expect(try children(basic, .answer) == [
            .column(.center, spacing: .m, fill: false, [.text("猫", .headword, .primary, .center), .audio(["n.mp3"])]),
            .divider,
            .column(.center, spacing: .m, fill: false, [.text("cat", .title, .primary, .center)]),
        ])
        let cloze = Fixtures.card(Fixtures.cloze, ["a {{c1::b}}", ""])
        // An empty Back Extra adds nothing, not even the divider.
        #expect(try children(cloze, .answer) == [.cloze(Cloze.render("a {{c1::b}}", clozeNumber: 1, side: .answer))])
    }

    @Test func webRendererHasNoBlocks() {
        let other = Notetype(id: 8, name: "Other", fields: ["A", "B"], templates: [TemplateSpec(name: "C", qfmt: "{{A}}<br>{{B}}", afmt: "")])
        let card = Fixtures.card(other, ["a", "b"])
        #expect(registry.renderer(for: card).blocks(for: card, side: .question) == nil)
    }
}
