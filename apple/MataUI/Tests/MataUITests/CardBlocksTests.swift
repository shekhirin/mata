import Testing
@testable import MataUI

/// Pins what each native renderer shows per side, as plain `CardBlock` data.
@Suite struct CardBlocksTests {
    let registry = CardRendererRegistry()

    func blocks(_ card: StudyCard, _ side: CardSide) throws -> CardBlock {
        try #require(registry.renderer(for: card).blocks(for: card, side: side))
    }

    /// Top-level children of a side's root column.
    func children(_ card: StudyCard, _ side: CardSide) throws -> [CardBlock] {
        guard case .column(.center, .l, false, let children) = try blocks(card, side) else {
            Issue.record("root must be the card column")
            return []
        }
        return children
    }

    static let kaishi = Notetype(id: 1, name: "Kaishi 1.5k", fields: [
        "Word", "Word Reading", "Word Meaning", "Word Furigana", "Word Audio", "Sentence",
        "Sentence Meaning", "Sentence Audio", "Pitch Accent", "Notes",
    ], templates: [TemplateSpec(name: "Card", qfmt: "{{Expression}}", afmt: "")])

    @Test func kaishiHidesReadingsUntilTheAnswer() throws {
        let card = Fixtures.card(Self.kaishi, [
            "読書", "どくしょ", "reading", "読[どく]書[しょ]", "[sound:w.mp3]", "<b>読書</b>が好き。",
            "I like reading.", "[sound:s.mp3]", "1", "note",
        ])
        #expect(try blocks(card, .question) == .column(.center, spacing: .l, fill: false, [
            .column(.center, spacing: .s, fill: false, [.text("読書", .headword, .primary, .leading)]),
        ]))
        let accent = try #require(PitchAccent(reading: "どくしょ", downstep: 1))
        #expect(try blocks(card, .answer) == .column(.center, spacing: .l, fill: false, [
            // Furigana replaces the separate reading line.
            .column(.center, spacing: .s, fill: false, [
                .furigana("読[どく]書[しょ]", .headword, hideEmphasis: false),
                .pitch(accent),
                .audio(["w.mp3"]),
            ]),
            .divider,
            .column(.leading, spacing: .m, fill: false, [
                .column(.center, spacing: .s, fill: true, [.text("reading", .title, .primary, .leading)]),
                .column(.center, spacing: .s, fill: true, [
                    .furigana("<b>読書</b>が好き。", .sentence, hideEmphasis: false),
                    .text("I like reading.", .caption, .secondary, .leading),
                    .audio(["s.mp3"]),
                ]),
                .section(title: "Notes", expanded: false, [.rich("note", .caption)]),
            ]),
        ]))
    }

    @Test func kaishiShowsReadingWithoutFurigana() throws {
        let card = Fixtures.card(Self.kaishi, ["読書", "どくしょ", "reading", "", "", "", "", "", "", ""])
        guard case .column(_, _, _, let head) = try children(card, .answer).first else {
            Issue.record("expected the headword column")
            return
        }
        #expect(head == [
            .text("読書", .headword, .primary, .leading),
            .text("どくしょ", .body, .secondary, .leading),
        ])
    }

    static let lapis = Notetype(id: 2, name: "Lapis", fields: [
        "Expression", "ExpressionFurigana", "ExpressionReading", "ExpressionAudio", "MainDefinition",
        "Sentence", "Glossary", "Hint", "IsClickCard", "IsAudioCard", "FreqSort", "MiscInfo",
    ], templates: [TemplateSpec(name: "Card", qfmt: "{{Expression}}", afmt: "")])

    func lapisCard(click: Bool = false, audio: Bool = false, main: String = "reading", freq: String = "") -> StudyCard {
        Fixtures.card(Self.lapis, [
            "読書", "読[どく]書[しょ]", "どくしょ", "[sound:w.mp3]", main, "本の<b>読書</b>。",
            "<ul><li>gloss</li></ul>", "a hint", click ? "x" : "", audio ? "x" : "", freq, "Book",
        ])
    }

    @Test func lapisWordCardFrontAndBack() throws {
        let card = lapisCard(freq: "1234")
        #expect(try children(card, .question) == [
            .frequency(try #require(LapisFrequency(rank: "1234", entries: nil))),
            .text("読書", .headword, .primary, .leading),
            .text("a hint", .caption, .secondary, .leading),
        ])
        let answer = try children(card, .answer)
        #expect(answer.count == 5)
        #expect(answer[1] == .furigana("読[どく]書[しょ]", .headword, hideEmphasis: false))
        // The word card already showed the headword, so the header holds only audio.
        #expect(answer[2] == .column(.center, spacing: .m, fill: true, [
            .row(spacing: .m, [.audio(["w.mp3"])]),
            .furigana("本の<b>読書</b>。", .sentence, hideEmphasis: false),
        ]))
        #expect(answer[3] == .divider)
        #expect(answer[4] == .column(.leading, spacing: .m, fill: false, [
            .rich("reading", .body),
            .section(title: "Glossary", expanded: false, [.rich("<ul><li>gloss</li></ul>", .body)]),
            .source("Book"),
        ]))
    }

    @Test func lapisGlossaryIsTheDefinitionWithoutAMainOne() throws {
        guard case .column(_, _, _, let definitions) = try children(lapisCard(main: ""), .answer).last else {
            Issue.record("expected the definitions column")
            return
        }
        #expect(definitions.first == .section(title: "Definition", expanded: true, [.rich("<ul><li>gloss</li></ul>", .body)]))
    }

    @Test func lapisClickCardBlanksTheWordUntilTheAnswer() throws {
        let card = lapisCard(click: true)
        #expect(try children(card, .question).first == .furigana("本の<b>読書</b>。", .sentence, hideEmphasis: true))
        let answer = try children(card, .answer)
        #expect(answer.first == .furigana("本の<b>読書</b>。", .sentence, hideEmphasis: false))
        guard case .column(_, _, _, let header) = answer[1] else {
            Issue.record("expected the header column")
            return
        }
        #expect(header.first == .row(spacing: .m, [
            .furigana("読[どく]書[しょ]", .headword, hideEmphasis: false),
            .audio(["w.mp3"]),
        ]))
    }

    @Test func lapisAudioCardPromptsWithSoundOnly() throws {
        let card = lapisCard(audio: true)
        #expect(try children(card, .question) == [
            .audio(["w.mp3"]),
            .text("a hint", .caption, .secondary, .leading),
        ])
        #expect(try children(card, .answer).first?.isColumn == true)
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

private extension CardBlock {
    var isColumn: Bool {
        if case .column = self { true } else { false }
    }
}
