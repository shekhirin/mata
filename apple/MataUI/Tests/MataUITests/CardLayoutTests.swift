import CoreGraphics
import Foundation
import Testing
@testable import MataUI

/// Lapis card refinements: footnotes, forms markers, frequency badge, compound ruby.
/// Synthetic fixtures with the shapes Yomitan writes (structure only, no real cards).
@Suite struct CardLayoutTests {
    @Test func tatoebaFootnotesAreDropped() {
        let html = """
        <div data-sc-content="example-sentence"><div data-sc-content="example-sentence-a">犬が走る。</div>\
        <div data-sc-content="example-sentence-b"><span lang="en">A dog runs.</span>\
        <span data-sc-content="attribution-footnote">[1]</span></div></div>\
        <div data-sc-content="attribution"><a href="https://example.org/j"><span>Dict A</span></a> | \
        Src B <a href="https://example.org/t1"><span>[1]</span></a><a href="https://example.org/t2"><span>[2]</span></a></div>
        """
        let blocks = RichHTML.blocks(html)
        guard case .example(_, let translation) = blocks.first else {
            Issue.record("expected an example block, got \(blocks)")
            return
        }
        #expect(translation == [.text("A dog runs.", [])])
        guard case .attribution(let attribution) = blocks.last else {
            Issue.record("expected attribution last")
            return
        }
        #expect(!attribution.contains { if case .link(let label, _) = $0 { label.hasPrefix("[") } else { false } })
        #expect(attribution.contains(.link("Dict A", url: URL(string: "https://example.org/j"))))
    }

    @Test func formsMarkersBecomeLabelledSymbols() {
        // Older exports: titled glyph divs; newer: empty spans styled by data-sc-class.
        let html = """
        <table><tr><th></th><th>語</th><th>言</th></tr>\
        <tr><th>ご</th><td><div title="high priority form">△</div></td>\
        <td data-sc-class="form-rare"><span title="rarely used form"></span></td></tr>\
        <tr><th>こ</th><td><div title="valid form/reading combination">◇</div></td>\
        <td data-sc-class="form-out"><span></span></td></tr></table>
        """
        guard case .table(let rows) = RichHTML.blocks(html).first else {
            Issue.record("expected a table")
            return
        }
        #expect(rows[1][1].content == [.symbol("△", label: "high priority form")])
        #expect(rows[1][2].content == [.symbol("▽", label: "rarely used form")])
        #expect(rows[2][1].content == [.symbol("◇", label: "valid form/reading combination")])
        #expect(rows[2][2].content == [.symbol("古", label: "archaic or obsolete reading")])
    }

    @Test func emptyTableColumnsAreDropped() {
        let html = "<table><tr><th></th><th>語</th><th></th></tr><tr><th>ご</th><td>x</td><td></td></tr></table>"
        guard case .table(let rows) = RichHTML.blocks(html).first else {
            Issue.record("expected a table")
            return
        }
        #expect(rows.map(\.count) == [2, 2])
    }

    @Test func frequencyBadgePrefersFreqSortAndListsEntries() {
        var notetype = Fixtures.lapis
        notetype.fields += ["Frequency", "FreqSort"]
        let fields = FieldRolesProbe.lapis(notetype)
        var values = Array(repeating: "", count: notetype.fields.count)
        values[0] = "語"
        values[7] = "gloss"
        values[8] = "<ul><li>DictA2㋕: 812</li><li>DictB: 1903㋕</li></ul>"
        values[9] = "812"
        let frequency = LapisFrequency(fields: fields, values: values)
        #expect(frequency?.rank == "812")
        #expect(frequency?.entries == ["DictA2㋕: 812", "DictB: 1903㋕"])

        values[9] = ""
        #expect(LapisFrequency(fields: fields, values: values)?.rank == "812")
        values[9] = LapisFrequency.unknownRank
        #expect(LapisFrequency(fields: fields, values: values) == nil)
        values[8] = ""
        values[9] = ""
        #expect(LapisFrequency(fields: fields, values: values) == nil)
    }

    @MainActor @Test func consecutiveReadingsFormOneCompoundThatMayOverhangKana() {
        let inlines = RichHTML.inlines("<ruby>頂<rt>ちょう</rt></ruby><ruby>上<rt>じょう</rt></ruby>へ")
        let cells = FuriganaText.cells(inlines, hideEmphasis: false)
        #expect(cells.first?.base == "頂上" && cells.first?.reading == "ちょうじょう")
        #expect(cells.first?.overhangLeading == false)
        #expect(cells.first?.overhangTrailing == true)

        let rich = RichInlineText.cells(inlines)
        #expect(rich.first == .ruby(base: "頂上", reading: "ちょうじょう", [], overhangLeading: false, overhangTrailing: true))
        // Kanji neighbours never take an overhang.
        #expect(!RubyText.acceptsOverhang(nil, "山"))
        #expect(RubyText.acceptsOverhang(nil, "は") && RubyText.acceptsOverhang(nil, "。"))
    }

    @MainActor @Test func closingPunctuationNeverStartsALine() {
        #expect(RichInlineText.tokens("だ。") == ["だ。"])
        #expect(RichInlineText.tokens("a, b") == ["a, ", "b"])
        let cells = FuriganaText.cells(RichHTML.inlines("食べた。"), hideEmphasis: false)
        #expect(cells.map(\.base) == ["食", "べ", "た。"])
    }

    @Test func rubyGeometryOverhangsBeforeSpacingTheBase() {
        let base = CGSize(width: 20, height: 24)
        let reading = CGSize(width: 36, height: 12)
        // Both sides open: the 16pt excess fits in 2 × 9.6pt, so the base keeps its width.
        let both = RubyLayout.geometry(base: base, reading: reading, leading: true, trailing: true)
        #expect(both.width == 20 && both.baseX == 0 && both.readingX == -8)
        // Neither side open: the base is spaced to the reading's width.
        let none = RubyLayout.geometry(base: base, reading: reading, leading: false, trailing: false)
        #expect(none.width == 36 && none.baseX == 8 && none.readingX == 0)
        // Only trailing open: the reading shifts right into the neighbour.
        let trailing = RubyLayout.geometry(base: base, reading: reading, leading: false, trailing: true)
        #expect(abs(trailing.width - 26.4) < 0.001 && trailing.readingX == 0)
    }

    @Test func conversionsAreMemoised() {
        let html = "<ul data-sc-content=\"glossary\"><li>one</li><li>two</li></ul>"
        #expect(RichHTML.blocks(html) == RichHTML.blocks(html))
        #expect(RichHTML.isRepresentable(html))
    }
}

/// Resolves Lapis roles the same way the registry does.
enum FieldRolesProbe {
    static func lapis(_ notetype: Notetype) -> LapisFields {
        FieldRoles(notetype.fields).lapis()!
    }
}
