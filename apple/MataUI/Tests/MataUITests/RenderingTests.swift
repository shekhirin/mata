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

    @Test func kaishiResolvesRoles() throws {
        let card = Fixtures.card(Fixtures.kaishi, Array(repeating: "x", count: 9))
        guard case .kaishi(let fields) = registry.renderer(for: card) else {
            Issue.record("expected kaishi renderer")
            return
        }
        #expect(fields.word == 0 && fields.reading == 1 && fields.meaning == 2)
        #expect(fields.audio == 6 && fields.picture == 8 && fields.furigana == nil)
    }

    @Test func kaishiSpacedFieldNamesAlsoMatch() {
        let spaced = Notetype(id: 9, name: "Kaishi 1.5k", fields: ["Word", "Word Reading", "Word Meaning", "Word Furigana", "Sentence"], templates: [])
        guard case .kaishi(let fields) = registry.renderer(for: Fixtures.card(spaced, ["a", "b", "c", "d", "e"])) else {
            Issue.record("expected kaishi renderer")
            return
        }
        #expect(fields.furigana == 3)
    }

    @Test func lapisResolvesRolesAndStyle() {
        var notetype = Fixtures.lapis
        notetype.fields += ["IsClickCard", "PitchPosition"]
        let values = ["読書", "どくしょ", "読[どく]書[しょ]", "s", "", "[sound:a.mp3]", "", "gloss", "x", "0"]
        guard case .lapis(let fields) = registry.renderer(for: Fixtures.card(notetype, values)) else {
            Issue.record("expected lapis renderer")
            return
        }
        #expect(fields.expression == 0 && fields.definition == 7 && fields.audio == 5 && fields.pitchPosition == 9)
        #expect(LapisCardStyle(fields: fields, values: values) == .click)
        var unset = values
        unset[8] = "<br>"
        #expect(LapisCardStyle(fields: fields, values: unset) == .word)
    }

    /// Yomitan mining output (structured-content glossary, HTML ruby sentence) renders
    /// natively; only markup the native model cannot reproduce uses the web template.
    @Test func lapisStaysNativeForYomitanHTML() {
        var notetype = Fixtures.lapis
        notetype.fields += ["IsClickCard", "PitchPosition"]
        let plain = ["読書", "どくしょ", "読[どく]書[しょ]", "s", "", "[sound:a.mp3]", "", "gloss", "x", "0"]
        var jitendex = plain
        jitendex[7] = #"<div class="yomitan-glossary"><ol><li data-dictionary="Jitendex.org"><ul data-sc-content="glossary"><li>to read</li><li>reading</li></ul></li></ol></div>"#
        var rubySentence = plain
        rubySentence[3] = "<ruby>本<rt>ほん</rt></ruby>を<b>読</b>む。"
        for values in [plain, jitendex, rubySentence] {
            guard case .lapis = registry.renderer(for: Fixtures.card(notetype, values)) else {
                Issue.record("expected the native Lapis renderer")
                return
            }
        }
        var scripted = plain
        scripted[7] = "<div>gloss</div><script>alert(1)</script>"
        #expect(registry.renderer(for: Fixtures.card(notetype, scripted)) == .web)
    }

    /// Current Lapis names the word-plus-sentence front "IsHintCard".
    @Test func lapisHintCardShowsWordAndSentence() {
        var notetype = Fixtures.lapis
        notetype.fields += ["IsHintCard"]
        let values = ["読書", "どくしょ", "読[どく]書[しょ]", "s", "", "", "", "gloss", "x"]
        guard case .lapis(let fields) = registry.renderer(for: Fixtures.card(notetype, values)) else {
            Issue.record("expected lapis renderer")
            return
        }
        #expect(LapisCardStyle(fields: fields, values: values) == .wordAndSentence)
    }

    @Test func nameWithoutSignatureFallsBackToWeb() {
        let fake = Notetype(id: 7, name: "Lapis", fields: ["Front", "Back"], templates: [])
        #expect(registry.renderer(for: Fixtures.card(fake, ["a", "b"])) == .web)
    }

    @Test func basicAndCloze() {
        #expect(registry.renderer(for: Fixtures.card(Fixtures.basic, ["猫", "cat"])) == .basic(front: 0, back: 1))
        #expect(registry.renderer(for: Fixtures.card(Fixtures.cloze, ["{{c1::x}}", ""])) == .cloze(text: 0, extra: 1))
    }

    @Test func reversedBasicAndComplexHTMLUseWeb() {
        #expect(registry.renderer(for: Fixtures.card(Fixtures.reversed, ["a", "b"], ord: 1)) == .web)
        #expect(registry.renderer(for: Fixtures.card(Fixtures.basic, ["<table><tr><td>x</td></tr></table>", "y"])) == .web)
    }

    @Test func userOverrideForcesWeb() {
        let forced = CardRendererRegistry(webViewNotetypes: [Fixtures.basic.id])
        #expect(forced.renderer(for: Fixtures.card(Fixtures.basic, ["猫", "cat"])) == .web)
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
