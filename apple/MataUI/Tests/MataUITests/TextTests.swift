import Testing
@testable import MataUI

@Suite struct FuriganaTests {
    @Test func multiplePairsInOneToken() {
        #expect(Furigana.parse("読[どく]書[しょ]") == [
            .ruby(base: "読", reading: "どく"),
            .ruby(base: "書", reading: "しょ"),
        ])
    }

    @Test func baseRunsBackToPreviousSpaceAndSwallowsIt() {
        // Matches Anki: " 食[た]べる" — the space is a separator, not text.
        #expect(Furigana.parse("毎朝 食[た]べる") == [
            .text("毎朝"),
            .ruby(base: "食", reading: "た"),
            .text("べる"),
        ])
    }

    @Test func baseWithoutSpaceTakesWholePrefix() {
        // Anki's regex is anchored at the earliest start, so the whole run is the base.
        #expect(Furigana.parse("十中八九[じっちゅうはっく]") == [.ruby(base: "十中八九", reading: "じっちゅうはっく")])
    }

    @Test func soundTagsAreLeftAlone() {
        #expect(Furigana.parse("[sound:a.mp3]") == [.text("[sound:a.mp3]")])
        #expect(Furigana.parse("x[sound:a.mp3]") == [.text("x[sound:a.mp3]")])
    }

    @Test func htmlTagEndStopsBase() {
        #expect(Furigana.parse("<b>漢[かん]</b>") == [.text("<b>"), .ruby(base: "漢", reading: "かん"), .text("</b>")])
    }

    @Test func unterminatedAndEmptyBracketsStayText() {
        #expect(Furigana.parse("漢[かん") == [.text("漢[かん")])
        #expect(Furigana.parse("[かん]") == [.text("[かん]")])
    }

    @Test func kanaAndKanjiFilters() {
        #expect(Furigana.kana("読[どく]書[しょ]する") == "どくしょする")
        #expect(Furigana.kanji("読[どく]書[しょ]する") == "読書する")
        #expect(Furigana.kana("日本 語[ご]") == "日本ご")
    }

    @Test func nbspIsTreatedAsSeparator() {
        #expect(Furigana.parse("今日&nbsp;漢[かん]") == [.text("今日"), .ruby(base: "漢", reading: "かん")])
    }
}

@Suite struct ClozeTests {
    @Test func questionHidesActiveAndShowsOthers() {
        let spans = Cloze.render("{{c1::Tokyo}} is in {{c2::Japan}}", clozeNumber: 1, side: .question)
        #expect(spans == [.hidden(placeholder: "[...]"), .plain(" is in Japan")])
    }

    @Test func answerRevealsActive() {
        let spans = Cloze.render("{{c1::Tokyo}} is in {{c2::Japan}}", clozeNumber: 2, side: .answer)
        #expect(spans == [.plain("Tokyo is in "), .revealed("Japan")])
    }

    @Test func hintBecomesPlaceholder() {
        let spans = Cloze.render("Capital: {{c1::Tokyo::city}}", clozeNumber: 1, side: .question)
        #expect(spans == [.plain("Capital: "), .hidden(placeholder: "[city]")])
        #expect(Cloze.render("{{c1::Tokyo::city}}", clozeNumber: 1, side: .answer) == [.revealed("Tokyo")])
    }

    @Test func multiOrdinalCloze() {
        #expect(Cloze.render("{{c1,2::x}}", clozeNumber: 2, side: .question) == [.hidden(placeholder: "[...]")])
        #expect(Cloze.clozeNumbers(in: "{{c1,3::x}} {{c2::y}}") == [1, 2, 3])
    }

    @Test func nestedClozes() {
        // Mirrors upstream rslib cloze tests: outer active hides inner entirely.
        let text = "foo {{c1::bar {{c2::baz}}}}"
        #expect(Cloze.render(text, clozeNumber: 1, side: .question) == [.plain("foo "), .hidden(placeholder: "[...]")])
        #expect(Cloze.render(text, clozeNumber: 2, side: .question) == [.plain("foo bar "), .hidden(placeholder: "[...]")])
        #expect(Cloze.render(text, clozeNumber: 1, side: .answer) == [.plain("foo "), .revealed("bar baz")])
    }

    @Test func unclosedClozeIsLiteral() {
        #expect(Cloze.render("{{c1::open", clozeNumber: 1, side: .question) == [.plain("{{c1::open")])
        #expect(Cloze.render("{{cx::no}}", clozeNumber: 1, side: .question) == [.plain("{{cx::no}}")])
    }
}

@Suite struct FieldTextTests {
    @Test func mediaReferencesInOrder() {
        let field = #"<img src="a.png"> word [sound:b.mp3] <IMG SRC='c d.jpg'>"#
        #expect(AnkiFieldText.mediaReferences(in: field) == [.image("a.png"), .sound("b.mp3"), .image("c d.jpg")])
    }

    @Test func plainTextKeepsLinesAndBullets() {
        #expect(AnkiFieldText.plainText("<ol><li>to eat</li><li>to live on</li></ol>") == "• to eat\n• to live on")
        #expect(AnkiFieldText.plainText("a<br>b [sound:x.mp3]&amp;c") == "a\nb &c")
    }

    @Test func simpleHTMLDetection() {
        #expect(AnkiFieldText.isSimpleHTML("<b>猫</b><br><img src=\"x.png\">"))
        #expect(!AnkiFieldText.isSimpleHTML("<table><tr><td>x</td></tr></table>"))
        #expect(!AnkiFieldText.isSimpleHTML("<script>alert(1)</script>"))
    }

    @Test func emphasisRuns() {
        #expect(EmphasisText.runs("休日は<b>読書</b>をする") == [
            .init(text: "休日は", emphasized: false),
            .init(text: "読書", emphasized: true),
            .init(text: "をする", emphasized: false),
        ])
    }
}

@Suite struct PitchAccentTests {
    @Test func moraeFuseSmallKana() {
        #expect(PitchAccent.morae(of: "きょうしゃ") == ["きょ", "う", "しゃ"])
        #expect(PitchAccent.morae(of: "がっこう") == ["が", "っ", "こ", "う"])
    }

    @Test func patterns() {
        // heiban: low-high…, particle high
        #expect(PitchAccent(reading: "さくら", downstep: 0)?.pattern == [false, true, true, true])
        // atamadaka
        #expect(PitchAccent(reading: "いのち", downstep: 1)?.pattern == [true, false, false, false])
        // nakadaka (drop after 2nd mora)
        #expect(PitchAccent(reading: "おかし", downstep: 2)?.pattern == [false, true, false, false])
        // odaka: drop onto the particle
        #expect(PitchAccent(reading: "はな", downstep: 2)?.pattern == [false, true, false])
        #expect(PitchAccent(reading: "はな", downstep: 3) == nil)
    }

    @Test func downstepsFromField() {
        #expect(PitchAccent.downsteps(in: "<span>0</span>, <span>[2]</span>, 0") == [0, 2])
        #expect(PitchAccent.downsteps(in: "") == [])
    }
}
