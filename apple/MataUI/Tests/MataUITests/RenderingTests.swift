import Foundation
import Testing
@testable import MataUI

enum Fixtures {
    // Field lists mirror e2e/lib/fixtures.py (default_*_notetype).
    static let kaishi = Notetype(
        id: 1, name: "Kaishi 1.5k",
        fields: ["Word", "WordReading", "WordMeaning", "Sentence", "SentenceReading", "SentenceMeaning", "WordAudio", "SentenceAudio", "Image"],
        templates: [TemplateSpec(name: "Recognition", qfmt: "{{Word}}<br>{{furigana:WordReading}}", afmt: "")]
    )
    static let lapis = Notetype(
        id: 2, name: "Lapis",
        fields: ["Expression", "ExpressionReading", "ExpressionFurigana", "Sentence", "SentenceAudio", "WordAudio", "Picture", "Glossary"],
        templates: [TemplateSpec(name: "Lapis Card", qfmt: "{{Expression}}", afmt: "")]
    )
    static let basic = Notetype(
        id: 3, name: "Basic", fields: ["Front", "Back"],
        templates: [TemplateSpec(name: "Card 1", qfmt: "{{Front}}", afmt: "{{FrontSide}}<hr id=answer>{{Back}}")]
    )
    static let cloze = Notetype(
        id: 4, name: "Cloze", fields: ["Text", "Back Extra"],
        templates: [TemplateSpec(name: "Cloze", qfmt: "{{cloze:Text}}", afmt: "{{cloze:Text}}<br>{{Back Extra}}")]
    )
    static let reversed = Notetype(
        id: 5, name: "Basic (and reversed card)", fields: ["Front", "Back"],
        templates: [
            TemplateSpec(name: "Card 1", qfmt: "{{Front}}", afmt: ""),
            TemplateSpec(name: "Card 2", qfmt: "{{Back}}", afmt: ""),
        ]
    )

    // Mirrors the shared "文法" grammar deck: 15 example fields, some left empty per note.
    static let grammar = Notetype(
        id: 6, name: "文法",
        fields: ["文型", "意味", "接続", "JLPTレベル", "備考"] + (1...15).map { "例文\($0)" },
        templates: [TemplateSpec(name: "recognition", qfmt: "<div id=\"concept\">{{文型}}</div>", afmt: "")]
    )

    static func card(_ notetype: Notetype, _ fields: [String], id: CardID = 1, ord: Int = 0, deck: DeckID = 1) -> StudyCard {
        StudyCard(id: id, noteID: id * 10, deckID: deck, ord: ord, notetype: notetype, fields: fields, questionHTML: "q\(id)", answerHTML: "a\(id)")
    }
}

@Suite struct RendererRegistryTests {
    let registry = CardRendererRegistry()

    func presetName(_ card: StudyCard) -> String? {
        if case .native(_, let name) = registry.renderer(for: card) { name } else { nil }
    }

    func blocks(_ card: StudyCard, _ side: CardSide, _ registry: CardRendererRegistry? = nil) -> [CardBlock] {
        guard case .column(_, _, _, let children)? = (registry ?? self.registry).renderer(for: card).blocks(for: card, side: side)
        else { return [] }
        return children
    }

    /// A Lapis-named notetype without a vocab model from the core has no native view.
    @Test func nameWithoutModelHasNoPreset() {
        let fake = Notetype(id: 7, name: "Lapis", fields: ["Expression", "Back"], templates: [TemplateSpec(name: "C", qfmt: "{{Expression}}", afmt: "")])
        #expect(registry.renderer(for: Fixtures.card(fake, ["a", "b"])) == .web(.noPreset))
    }

    @Test func basicAndCloze() {
        #expect(presetName(Fixtures.card(Fixtures.basic, ["猫", "cat"])) == "Basic")
        #expect(presetName(Fixtures.card(Fixtures.cloze, ["{{c1::x}}", ""])) == "Cloze")
    }

    /// The reverse card of "Basic (and reversed card)" asks the back and answers the front.
    @Test func reversedBasicSwapsSides() {
        let card = Fixtures.card(Fixtures.reversed, ["猫", "cat"], ord: 1)
        #expect(presetName(card) == "Basic")
        guard case .column(_, _, _, let question)? = blocks(card, .question).first else {
            Issue.record("expected the question field")
            return
        }
        #expect(question.first == .text("cat", .headword, .primary, .center))
    }

    func grammarCard(examples: Int, level: String = "N5", notes: String = "") -> StudyCard {
        let examples = (1...15).map { $0 <= examples ? "例\($0)<strong>すぎ</strong>" : "" }
        return Fixtures.card(Fixtures.grammar, ["<h2>～すぎです</h2>", "非常に〜だ。", "V（ます形）ます + すぎです。", level, notes] + examples)
    }

    /// The question stages the pattern over the deck template's three prompt examples.
    @Test func grammarQuestionStagesThePatternOverExamples() {
        let card = grammarCard(examples: 5)
        #expect(presetName(card) == "Grammar")
        let question = blocks(card, .question)
        #expect(question.first == .stage([.text("～すぎです", .headword, .primary, .center)]))
        guard case .column(_, _, _, let examples)? = question.last else {
            Issue.record("expected the prompt examples, got \(question)")
            return
        }
        #expect(examples == (1...3).map { .quote([.rich("例\($0)<strong>すぎ</strong>", .sentence)]) })
    }

    /// The answer keeps the stage, explains the pattern, then lists every filled example.
    @Test func grammarAnswerExplainsAndListsEveryExample() {
        let card = grammarCard(examples: 2, notes: "助言に使う。")
        let answer = blocks(card, .answer)
        #expect(answer.first == .stage([.text("～すぎです", .headword, .primary, .center)]))
        #expect(answer.contains(.column(.leading, spacing: .m, fill: true, [
            .chips(["N5"]),
            .rich("非常に〜だ。", .title),
            .section(title: "接続", expanded: true, [.rich("V（ます形）ます + すぎです。", .body)]),
            .section(title: "備考", expanded: true, [.rich("助言に使う。", .body)]),
        ])))
        #expect(answer.contains(.divider))
        #expect(answer.last == .column(.leading, spacing: .m, fill: true,
                                       (1...2).map { .quote([.rich("例\($0)<strong>すぎ</strong>", .sentence)]) }))
    }

    @Test func grammarOptionalFieldsDropOut() {
        let answer = blocks(grammarCard(examples: 1, level: ""), .answer)
        #expect(answer.contains(.column(.leading, spacing: .m, fill: true, [
            .rich("非常に〜だ。", .title),
            .section(title: "接続", expanded: true, [.rich("V（ます形）ます + すぎです。", .body)]),
        ])))
    }

    /// Without numbered examples, or with a template that does not ask the pattern, the
    /// notetype keeps its HTML.
    @Test func grammarNeedsExamplesAndAPatternPrompt() {
        let noExamples = Notetype(id: 8, name: "文法", fields: ["文型", "意味"], templates: Fixtures.grammar.templates)
        #expect(registry.renderer(for: Fixtures.card(noExamples, ["a", "b"])) == .web(.noPreset))
        var reversed = Fixtures.grammar
        reversed.templates = [TemplateSpec(name: "production", qfmt: "{{意味}}", afmt: "")]
        #expect(registry.renderer(for: Fixtures.card(reversed, grammarCard(examples: 1).fields)) == .web(.noPreset))
    }

    @Test func complexHTMLUsesTheNotetypeHTML() {
        let card = Fixtures.card(Fixtures.basic, ["<table><tr><td>x</td></tr></table>", "y"])
        #expect(registry.renderer(for: card) == .web(.unsupportedMarkup(field: "Front")))
    }

    @Test func htmlChoiceOverridesThePreset() {
        let card = Fixtures.card(Fixtures.basic, ["猫", "cat"])
        #expect(CardRendererRegistry(htmlNotetypes: [Fixtures.basic.id]).renderer(for: card) == .web(.chosen))
        #expect(presetName(card) == "Basic")
    }

    /// Field references follow a field through renames by its Anki id, and refuse a
    /// different field that took a deleted field's name.
    @Test func fieldRefsMatchByIdBeforeName() {
        let original = Notetype(id: 20, name: "Vocab", fields: ["Word", "Meaning"], fieldIDs: [101, 102], templates: [])
        let meaning = FieldRef(original, 1)
        let renamed = Notetype(id: 20, name: "Vocab", fields: ["Definition", "Word"], fieldIDs: [102, 101], templates: [])
        #expect(meaning.index(in: renamed) == 0)
        let replaced = Notetype(id: 20, name: "Vocab", fields: ["Word", "Meaning"], fieldIDs: [101, 999], templates: [])
        #expect(meaning.index(in: replaced) == nil)
        #expect(FieldRef(id: nil, name: "Meaning").index(in: replaced) == 1)
    }
}

@Suite struct MediaURLTests {
    @Test func roundTripsOrdinaryNames() throws {
        for name in ["a.png", "読書 audio.mp3", "100%.jpg", "a#b?.webp"] {
            let url = try #require(MediaURL.url(for: name))
            #expect(MediaURL.filename(from: url) == name)
        }
    }

    @Test func relativeSrcResolvesAgainstBase() throws {
        let url = try #require(URL(string: "kaishi_bread.png", relativeTo: MediaURL.baseURL))
        #expect(MediaURL.filename(from: url.absoluteURL) == "kaishi_bread.png")
    }

    @Test func rejectsTraversalAndForeignURLs() {
        let hostile = [
            "mata-media://media/../secret",
            "mata-media://media/%2E%2E",
            "mata-media://media/a%2Fb",
            "mata-media://media/a%5Cb",
            "mata-media://media/sub/file.png",
            "mata-media://media/",
            "mata-media://media/%00x",
            "mata-media://media/.mata_tmp.x",
            "mata-media://other/file.png",
            "file:///etc/passwd",
            "https://example.com/a.png",
        ]
        for raw in hostile {
            let url = URL(string: raw)
            #expect(url.flatMap(MediaURL.filename(from:)) == nil, "\(raw) must be rejected")
        }
        #expect(MediaURL.url(for: "../x") == nil)
        #expect(MediaURL.url(for: String(repeating: "a", count: 256)) == nil)
    }

    @Test func soundLinks() throws {
        let html = AnkiHTMLDocument.replacingSoundTags("x [sound:読 a.mp3] [sound:../evil.mp3]")
        #expect(html.contains("mata-sound://play/"))
        #expect(!html.contains("evil"))
        let url = try #require(URL(string: "mata-sound://play/%E8%AA%AD%20a.mp3"))
        #expect(AnkiHTMLDocument.soundFilename(from: url) == "読 a.mp3")
        #expect(AnkiHTMLDocument.soundFilename(from: URL(string: "mata-sound://play/a%2F..%2Fb")!) == nil)
    }

    @Test func documentHasNoNetworkCSP() {
        let doc = AnkiHTMLDocument.build(bodyHTML: "<b>x</b>", css: ".card{}", ord: 1, nightMode: true, platformClasses: "mobile iphone ios")
        #expect(doc.contains(#"<html class="mobile iphone ios">"#))
        #expect(doc.contains("default-src 'none'"))
        #expect(doc.contains("connect-src 'none'"))
        #expect(doc.contains(#"class="card card2 nightMode night_mode""#))
    }
}

