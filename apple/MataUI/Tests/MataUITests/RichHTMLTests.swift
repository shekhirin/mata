import Foundation
import Testing
@testable import MataUI

/// Synthetic fixtures with the shapes Yomitan writes into Lapis fields (structure only).
@Suite struct RichHTMLTests {
    static let jitendex = """
    <div style="text-align: left;" class="yomitan-glossary"><ol><li data-dictionary="Dict A [2025-01-01]">\
    <i>(★, Dict A)</i> <span><div>\
    <span title="verb" style="font-weight:bold;background-color:#565656;">verb</span>\
    <span class="gloss-sc-span" title="transitive" data-sc-code="vt" data-sc-content="part-of-speech-info">transitive</span>\
    <ol><li style="padding-left:0.25em;list-style-type:&quot;①&quot;" data-sc-sense-number="1">\
    <ul data-sc-content="glossary"><li>to eat</li><li>to consume</li></ul>\
    <div data-sc-content="extra-info"><div><div data-sc-content="example-sentence">\
    <div data-sc-content="example-sentence-a"><ruby>魚<rt>さかな</rt></ruby>を\
    <span data-sc-content="example-keyword"><ruby>食<rt>た</rt></ruby>べた</span>。</div>\
    <div data-sc-content="example-sentence-b">I ate fish.</div></div></div></div></li>\
    <li style="list-style-type:'②'" data-sc-sense-number="2"><ul data-sc-content="glossary"><li>to live on</li></ul></li></ol>\
    <ul><li data-sc-content="forms"><span>forms</span><div><table><tr><th></th><th>食べる</th></tr>\
    <tr><th>たべる</th><td>有</td></tr></table></div></li></ul>\
    </div></span>\
    <div data-sc-content="attribution"><a href="https://example.org/a"><span>Src A</span><span style="display:none;">x</span></a> | \
    <a href="https://example.org/b"><span>Src B</span></a></div>\
    </li></ol><style>.x{color:red}</style></div>
    """

    @Test func parsesTolerantly() {
        let nodes = HTMLParser.parse("a &amp; b<br><b>c<i>d</b> e</i> &#x3042;&nbsp;< f <!-- c -->")
        let text = nodes.map(\.textContent).joined()
        #expect(text == "a & bcd e あ < f ")
    }

    @Test func yomitanGlossaryBecomesSensesTagsExamplesFormsAndAttribution() {
        let blocks = RichHTML.blocks(Self.jitendex)
        func all(_ blocks: [RichBlock]) -> [RichBlock] {
            blocks.flatMap { block -> [RichBlock] in
                switch block {
                case .list(_, let items): [block] + items.flatMap(all)
                case .section(_, let inner): [block] + all(inner)
                default: [block]
                }
            }
        }
        let flat = all(blocks)
        // Sense list with Jitendex's own markers.
        #expect(flat.contains { if case .list(let markers, _) = $0 { markers == ["①", "②"] } else { false } })
        // Glosses of sense 1.
        #expect(flat.contains { $0 == .glosses([[.text("to eat", [])], [.text("to consume", [])]]) })
        // Tag chips from both Jitendex variants.
        let chips = flat.flatMap { block -> [String] in
            guard case .paragraph(let inlines) = block else { return [] }
            return inlines.compactMap { if case .chip(let label) = $0 { label } else { nil } }
        }
        #expect(chips == ["verb", "transitive"])
        // Example: ruby kept, keyword emphasised, translation separate.
        let example = flat.first { if case .example = $0 { true } else { false } }
        guard case .example(let sentence, let translation)? = example else {
            Issue.record("no example block")
            return
        }
        #expect(sentence.first == .ruby(base: "魚", reading: "さかな", []))
        #expect(sentence.contains(.ruby(base: "食", reading: "た", .emphasis)))
        #expect(translation == [.text("I ate fish.", [])])
        // Forms table and attribution links; display:none and <style> dropped.
        #expect(flat.contains { if case .table(let rows) = $0 { rows.count == 2 && rows[0][1].isHeader } else { false } })
        let attribution = flat.first { if case .attribution = $0 { true } else { false } }
        #expect(attribution == .attribution([
            .link("Src A", url: URL(string: "https://example.org/a")),
            .text(" | ", []),
            .link("Src B", url: URL(string: "https://example.org/b")),
        ]))
        #expect(!RichHTML.plainText(Self.jitendex).contains("color:red"))
    }

    @MainActor @Test func sentenceInlinesMixHTMLRubyBracketFuriganaAndEmphasis() {
        let inlines = RichHTML.inlines(#"<ruby>彼<rt>かれ</rt></ruby>は<b>危険[きけん]</b>を<span class="term">侮</span>った。"#)
        #expect(inlines == [
            .ruby(base: "彼", reading: "かれ", []),
            .text("は", []),
            .ruby(base: "危険", reading: "きけん", .emphasis),
            .text("を", []),
            .text("侮", .emphasis),
            .text("った。", []),
        ])
        let cells = FuriganaText.cells(inlines, hideEmphasis: true)
        #expect(cells.first?.reading == "かれ")
        #expect(cells.filter(\.hidden).map(\.base) == ["危険", "侮"])
    }

    @Test func representability() {
        #expect(RichHTML.isRepresentable(Self.jitendex))
        #expect(RichHTML.isRepresentable("plain [sound:a.mp3] text"))
        #expect(!RichHTML.isRepresentable("<div><iframe src=x></iframe></div>"))
        #expect(!RichHTML.isRepresentable("<script>x()</script>"))
    }

    @Test func kaishiPitchGraphYieldsDownstep() {
        let low = #"<span style="color: royalblue;">あ</span>"#
        func high(_ kana: String, drop: Bool) -> String {
            let line = "border-top-style:solid;" + (drop ? "border-right-style:solid;" : "")
            return #"<span style="display:inline-block;"><span style="display:inline;">\#(kana)</span><span style="\#(line)"></span></span>"#
        }
        // あ(low) め(high)↓ → nakadaka/odaka at mora 2 for a 2-mora word = odaka (2).
        #expect(PitchAccent.downsteps(in: low + high("め", drop: true)) == [2])
        // あ(low) か(high) い(high) with no drop → heiban.
        #expect(PitchAccent.downsteps(in: low + high("か", drop: false) + high("い", drop: false)) == [0])
        // Digits still win when present.
        #expect(PitchAccent.downsteps(in: "<span>1</span>") == [1])
    }
}
