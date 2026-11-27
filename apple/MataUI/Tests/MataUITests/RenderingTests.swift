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

    static func card(_ notetype: Notetype, _ fields: [String], id: CardID = 1, ord: Int = 0, deck: DeckID = 1) -> StudyCard {
        StudyCard(id: id, noteID: id * 10, deckID: deck, ord: ord, notetype: notetype, fields: fields, questionHTML: "q\(id)", answerHTML: "a\(id)")
    }
}

@Suite struct RendererRegistryTests {
    let registry = CardRendererRegistry()

    func presetName(_ card: StudyCard) -> String? {
        if case .native(_, .preset(let name)) = registry.renderer(for: card) { name } else { nil }
    }

    func blocks(_ card: StudyCard, _ side: CardSide, _ registry: CardRendererRegistry? = nil) -> [CardBlock] {
        guard case .column(_, _, _, let children)? = (registry ?? self.registry).renderer(for: card).blocks(for: card, side: side)
        else { return [] }
        return children
    }

    @Test func kaishiResolvesRoles() throws {
        let fields = try #require(FieldRoles(Fixtures.kaishi.fields).kaishi())
        #expect(fields.word == 0 && fields.reading == 1 && fields.meaning == 2)
        #expect(fields.audio == 6 && fields.picture == 8 && fields.furigana == nil)
        #expect(presetName(Fixtures.card(Fixtures.kaishi, Array(repeating: "x", count: 9))) == "Kaishi 1.5k")
    }

    @Test func kaishiSpacedFieldNamesAlsoMatch() {
        let spaced = Notetype(id: 9, name: "Kaishi 1.5k", fields: ["Word", "Word Reading", "Word Meaning", "Word Furigana", "Sentence"], templates: [TemplateSpec(name: "R", qfmt: "{{Word}}", afmt: "")])
        #expect(FieldRoles(spaced.fields).kaishi()?.furigana == 3)
        #expect(presetName(Fixtures.card(spaced, ["a", "b", "c", "d", "e"])) == "Kaishi 1.5k")
    }

    @Test func lapisFlagFieldsPickTheCardStyle() {
        var notetype = Fixtures.lapis
        notetype.fields += ["IsClickCard", "PitchPosition"]
        let values = ["読書", "どくしょ", "読[どく]書[しょ]", "s<b>w</b>", "", "[sound:a.mp3]", "", "gloss", "x", "0"]
        let click = Fixtures.card(notetype, values)
        #expect(presetName(click) == "Lapis")
        #expect(blocks(click, .question).first == .furigana("s<b>w</b>", .sentence, hideEmphasis: true))
        var unset = values
        unset[8] = "<br>"
        #expect(blocks(Fixtures.card(notetype, unset), .question).first == .text("読書", .headword, .primary, .leading))
    }

    /// Yomitan mining output (structured-content glossary, HTML ruby sentence) renders
    /// natively; only markup the native model cannot reproduce uses the HTML.
    @Test func lapisStaysNativeForYomitanHTML() {
        var notetype = Fixtures.lapis
        notetype.fields += ["IsClickCard", "PitchPosition"]
        let plain = ["読書", "どくしょ", "読[どく]書[しょ]", "s", "", "[sound:a.mp3]", "", "gloss", "x", "0"]
        var jitendex = plain
        jitendex[7] = #"<div class="yomitan-glossary"><ol><li data-dictionary="Jitendex.org"><ul data-sc-content="glossary"><li>to read</li><li>reading</li></ul></li></ol></div>"#
        var rubySentence = plain
        rubySentence[3] = "<ruby>本<rt>ほん</rt></ruby>を<b>読</b>む。"
        for values in [plain, jitendex, rubySentence] {
            #expect(presetName(Fixtures.card(notetype, values)) == "Lapis")
        }
        var scripted = plain
        scripted[7] = "<div>gloss</div><script>alert(1)</script>"
        #expect(registry.renderer(for: Fixtures.card(notetype, scripted)) == .web(.unsupportedMarkup(field: "Glossary")))
    }

    /// Current Lapis names the word-plus-sentence front "IsHintCard".
    @Test func lapisHintCardShowsWordAndSentence() {
        var notetype = Fixtures.lapis
        notetype.fields += ["IsHintCard"]
        let card = Fixtures.card(notetype, ["読書", "どくしょ", "読[どく]書[しょ]", "s", "", "", "", "gloss", "x"])
        #expect(blocks(card, .question) == [
            .text("読書", .headword, .primary, .leading),
            .furigana("s", .sentence, hideEmphasis: false),
        ])
    }

    @Test func nameWithoutSignatureHasNoPreset() {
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

    @Test func complexHTMLUsesTheNotetypeHTML() {
        let card = Fixtures.card(Fixtures.basic, ["<table><tr><td>x</td></tr></table>", "y"])
        #expect(registry.renderer(for: card) == .web(.unsupportedMarkup(field: "Front")))
    }

    @Test func userChoicesOverridePresets() {
        let key = TemplateKey(notetypeID: Fixtures.basic.id, templateIndex: 0)
        let card = Fixtures.card(Fixtures.basic, ["猫", "cat"])
        #expect(CardRendererRegistry(renderings: [key: .web]).renderer(for: card) == .web(.chosen))

        let backOnly = TemplateLayout(base: NativeLayout([
            LayoutNode(.text(field: FieldRef(Fixtures.basic, 1), font: .title, tone: .primary, alignment: .center)),
        ]), markup: .simple)
        let custom = CardRendererRegistry(renderings: [key: .native(backOnly)])
        #expect(custom.renderer(for: card) == .native(backOnly, source: .custom))
        #expect(blocks(card, .question, custom) == [.text("cat", .title, .primary, .center)])
    }

    /// Layouts follow a field through renames by its Anki id, and refuse to bind to a
    /// different field that took a deleted field's name.
    @Test func fieldIdsSurviveRenamesAndCatchImpostors() {
        let original = Notetype(id: 20, name: "Vocab", fields: ["Word", "Meaning"], fieldIDs: [101, 102], templates: [TemplateSpec(name: "C", qfmt: "{{Word}}", afmt: "")])
        let layout = TemplateLayout(base: NativeLayout([
            LayoutNode(.text(field: FieldRef(original, 1), font: .body, tone: .primary, alignment: .leading)),
        ]), markup: .simple)
        let registry = CardRendererRegistry(renderings: [TemplateKey(notetypeID: 20, templateIndex: 0): .native(layout)])

        let renamed = Notetype(id: 20, name: "Vocab", fields: ["Definition", "Word"], fieldIDs: [102, 101], templates: original.templates)
        #expect(blocks(Fixtures.card(renamed, ["dog", "犬"]), .question, registry) == [.text("dog", .body, .primary, .leading)])

        let replaced = Notetype(id: 20, name: "Vocab", fields: ["Word", "Meaning"], fieldIDs: [101, 999], templates: original.templates)
        #expect(registry.renderer(for: Fixtures.card(replaced, ["犬", "dog"])) == .web(.missingFields(["Meaning"])))
    }

    @Test func renderingsRoundTripThroughStorage() throws {
        let kaishi = try #require(LayoutPresets.preset(for: Fixtures.kaishi, templateIndex: 0))
        let lapis = try #require(LayoutPresets.preset(for: Fixtures.lapis, templateIndex: 0))
        for rendering in [TemplateRendering.web, .native(kaishi.layout), .native(lapis.layout)] {
            #expect(try TemplateRendering(storedJSON: rendering.storedJSON()) == rendering)
        }
        #expect(throws: (any Error).self) { try TemplateRendering(storedJSON: #"{"version":2,"rendering":{"web":{}}}"#) }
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

@Suite struct LayoutEditingTests {
    @Test func everyKindMakesItsOwnKind() {
        let field = FieldRef(Fixtures.basic, 0)
        for kind in LayoutElementKind.allCases {
            #expect(kind.make(field: field).kind == kind)
        }
    }

    /// Without a preset, a custom layout starts from what the template mentions: the
    /// question's fields up top, the answer's below the divider, nothing else.
    @Test func starterFollowsTheTemplate() {
        let notetype = Notetype(id: 30, name: "Vocab", fields: ["Word", "Meaning", "Private"], templates: [
            TemplateSpec(name: "C", qfmt: "{{Word}}", afmt: "{{FrontSide}}<hr id=answer>{{Meaning}}"),
        ])
        let starter = TemplateLayout.starter(for: notetype, templateIndex: 0)
        #expect(starter.referencedFields.map(\.name) == ["Word", "Meaning"])
        let card = Fixtures.card(notetype, ["犬", "dog", "secret"])
        let registry = CardRendererRegistry(renderings: [TemplateKey(notetypeID: 30, templateIndex: 0): .native(starter)])
        guard case .column(_, _, _, let answer)? = registry.renderer(for: card).blocks(for: card, side: .answer) else {
            Issue.record("expected a native answer")
            return
        }
        #expect(answer.count == 3)
        #expect(answer[1] == .divider)
    }

    @Test func childrenEditsKeepContainerOptions() {
        let column = LayoutElement.column(alignment: .leading, spacing: .s, fill: true, children: [])
        let child = LayoutNode(.divider)
        #expect(column.withChildren([child]) == .column(alignment: .leading, spacing: .s, fill: true, children: [child]))
        #expect(LayoutElement.divider.withChildren([child]) == .divider)
    }
}
