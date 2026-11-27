import SwiftUI

/// Native rendering of mining-field HTML (Yomitan glossaries, sentences with ruby) in
/// Mata's own typography instead of the notetype's web template.
public struct RichHTMLView: View {
    var blocks: [RichBlock]
    var font: Font
    var client: any MataCoreClient

    public init(_ html: String, font: Font = TypeScale.body, client: any MataCoreClient) {
        self.blocks = RichHTML.blocks(html)
        self.font = font
        self.client = client
    }

    init(blocks: [RichBlock], font: Font, client: any MataCoreClient) {
        self.blocks = blocks
        self.font = font
        self.client = client
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: Spacing.s) {
            ForEach(Array(blocks.enumerated()), id: \.offset) { _, block in
                RichBlockView(block: block, font: font, client: client)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

struct RichBlockView: View {
    var block: RichBlock
    var font: Font
    var client: any MataCoreClient
    @Environment(\.mataTheme) private var theme

    var body: some View {
        content
    }

    @ViewBuilder private var content: some View {
        switch block {
        case .paragraph(let inlines):
            RichInlineText(inlines, font: font, leading: true)
        case .glosses(let glosses):
            RichInlineText(Self.joined(glosses), font: font, leading: true)
        case .list(let markers, let items):
            VStack(alignment: .leading, spacing: Spacing.s) {
                ForEach(Array(items.enumerated()), id: \.offset) { index, item in
                    HStack(alignment: .firstTextBaseline, spacing: Spacing.s) {
                        Text(markers[index])
                            .font(font)
                            .foregroundStyle(theme.palette.secondaryText)
                            .monospacedDigit()
                        nested(item)
                    }
                }
            }
        case .example(let sentence, let translation):
            VStack(alignment: .leading, spacing: Spacing.xs) {
                RichInlineText(sentence, font: font, leading: true)
                if !translation.isEmpty {
                    RichInlineText(translation, font: TypeScale.caption, leading: true)
                        .foregroundStyle(theme.palette.secondaryText)
                }
            }
            .padding(.vertical, Spacing.s)
            .padding(.horizontal, Spacing.m)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(theme.palette.surface, in: RoundedRectangle(cornerRadius: 8))
            .overlay(alignment: .leading) {
                RoundedRectangle(cornerRadius: 1.5)
                    .fill(theme.palette.accent.opacity(0.6))
                    .frame(width: 3)
                    .padding(.vertical, Spacing.xs)
            }
        case .table(let rows):
            Grid(alignment: .leading, horizontalSpacing: 0, verticalSpacing: 0) {
                ForEach(Array(rows.enumerated()), id: \.offset) { _, row in
                    GridRow {
                        ForEach(Array(row.enumerated()), id: \.offset) { _, cell in
                            let isMarker = cell.content.count == 1 && { if case .symbol = cell.content[0] { true } else { false } }()
                            RichInlineText(cell.content, font: TypeScale.caption, leading: !isMarker)
                                .fontWeight(cell.isHeader ? .semibold : nil)
                                .padding(.horizontal, Spacing.s)
                                .padding(.vertical, Spacing.xs)
                                .frame(maxWidth: .infinity, alignment: isMarker ? .center : .leading)
                                .overlay(Rectangle().stroke(theme.palette.divider, lineWidth: 0.5))
                        }
                    }
                }
            }
            .fixedSize(horizontal: false, vertical: true)
        case .attribution(let inlines):
            RichInlineText(inlines, font: .footnote, leading: true)
                .foregroundStyle(theme.palette.secondaryText)
                .frame(maxWidth: .infinity, alignment: .trailing)
        case .section(let title, let blocks):
            VStack(alignment: .leading, spacing: Spacing.xs) {
                if !title.isEmpty {
                    RichInlineText(title, font: TypeScale.caption, leading: true)
                        .foregroundStyle(theme.palette.secondaryText)
                }
                nested(blocks)
            }
        case .image(let name):
            MediaImage(filename: name, client: client).frame(maxHeight: 200)
        case .note(let inlines):
            RichInlineText(inlines, font: .footnote, leading: true)
                .italic()
                .foregroundStyle(theme.palette.secondaryText)
        }
    }

    /// Recursion goes through `AnyView`: an opaque body cannot contain itself.
    private func nested(_ blocks: [RichBlock]) -> AnyView {
        AnyView(RichHTMLView(blocks: blocks, font: font, client: client))
    }

    /// Glosses of one sense on one line, separated as in Lapis.
    static func joined(_ glosses: [[RichInline]]) -> [RichInline] {
        var out: [RichInline] = []
        for (index, gloss) in glosses.enumerated() {
            if index > 0 { out.append(.text(" | ", .secondary)) }
            out += gloss
        }
        return out
    }
}

/// One run of inline content. Prose without ruby is a single `Text` so it wraps and
/// selects like text; ruby or tag chips need per-cell layout.
struct RichInlineText: View {
    var inlines: [RichInline]
    var font: Font
    var leading: Bool
    @Environment(\.mataTheme) private var theme

    init(_ inlines: [RichInline], font: Font, leading: Bool) {
        self.inlines = inlines
        self.font = font
        self.leading = leading
    }

    private var needsCells: Bool {
        inlines.contains {
            switch $0 {
            case .ruby, .chip, .symbol: true
            default: false
            }
        }
    }

    var body: some View {
        if needsCells {
            FlowLayout(spacing: 0, lineSpacing: Spacing.xs, leading: leading) {
                ForEach(Array(cells.enumerated()), id: \.offset) { _, cell in
                    cellView(cell)
                }
            }
        } else {
            Text(attributed)
                .font(font)
                .multilineTextAlignment(leading ? .leading : .center)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    private var attributed: AttributedString {
        var out = AttributedString()
        for inline in inlines {
            switch inline {
            case .text(let text, let style):
                out += styled(text, style)
            case .ruby(let base, _, let style):
                out += styled(base, style)
            case .link(let label, let url):
                var part = AttributedString(label)
                if let url {
                    part.link = url
                    part.foregroundColor = theme.palette.accent
                }
                out += part
            case .chip(let label):
                out += styled(label, .secondary)
            case .symbol(let glyph, _):
                out += styled(glyph, .secondary)
            case .lineBreak:
                out += AttributedString("\n")
            }
        }
        return out
    }

    private func styled(_ text: String, _ style: RichStyle) -> AttributedString {
        var part = AttributedString(text)
        var intent: InlinePresentationIntent = []
        if style.contains(.bold) || style.contains(.emphasis) { intent.insert(.stronglyEmphasized) }
        if style.contains(.italic) { intent.insert(.emphasized) }
        if !intent.isEmpty { part.inlinePresentationIntent = intent }
        if style.contains(.emphasis) {
            part.foregroundColor = theme.palette.accent
        } else if style.contains(.secondary) {
            part.foregroundColor = theme.palette.secondaryText
        }
        return part
    }

    // MARK: Cells

    enum Cell: Equatable {
        case word(String, RichStyle)
        case ruby(base: String, reading: String, RichStyle, overhangLeading: Bool, overhangTrailing: Bool)
        case link(String, URL?)
        case chip(String)
        case symbol(String, label: String)
        case lineBreak
    }

    private var cells: [Cell] { Self.cells(inlines) }

    static func cells(_ inlines: [RichInline]) -> [Cell] {
        var out: [Cell] = []
        for inline in inlines {
            switch inline {
            case .text(let text, let style):
                out += tokens(text).map { .word($0, style) }
            case .ruby(let base, let reading, let style):
                // Consecutive readings form one compound, as in `FuriganaText`.
                if case .ruby(let lastBase, let lastReading, let lastStyle, _, _)? = out.last, lastStyle == style {
                    out[out.count - 1] = .ruby(base: lastBase + base, reading: lastReading + reading, style,
                                               overhangLeading: false, overhangTrailing: false)
                } else {
                    out.append(.ruby(base: base, reading: reading, style, overhangLeading: false, overhangTrailing: false))
                }
            case .link(let label, let url):
                out.append(.link(label, url))
            case .chip(let label):
                out.append(.chip(label))
            case .symbol(let glyph, let label):
                out.append(.symbol(glyph, label: label))
            case .lineBreak:
                out.append(.lineBreak)
            }
        }
        func acceptsOverhang(_ index: Int) -> Bool {
            guard out.indices.contains(index), case .word(let text, _) = out[index] else { return false }
            return RubyText.acceptsOverhang(nil, text)
        }
        for index in out.indices {
            if case .ruby(let base, let reading, let style, _, _) = out[index] {
                out[index] = .ruby(base: base, reading: reading, style,
                                   overhangLeading: acceptsOverhang(index - 1),
                                   overhangTrailing: acceptsOverhang(index + 1))
            }
        }
        return out
    }

    /// Break opportunities: every CJK character, and Latin words with their trailing space.
    static func tokens(_ text: String) -> [String] {
        var out: [String] = []
        var word = ""
        for c in text {
            if c.isASCII {
                word.append(c)
                if c.isWhitespace {
                    out.append(word)
                    word = ""
                }
            } else if RubyText.isLineStartProhibited(String(c)), !word.isEmpty || !out.isEmpty {
                // "。" and friends never start a line: keep them with what precedes.
                if !word.isEmpty {
                    out.append(word + String(c))
                    word = ""
                } else {
                    out[out.count - 1] += String(c)
                }
            } else {
                if !word.isEmpty {
                    out.append(word)
                    word = ""
                }
                out.append(String(c))
            }
        }
        if !word.isEmpty { out.append(word) }
        return out
    }

    @ViewBuilder private func cellView(_ cell: Cell) -> some View {
        switch cell {
        case .word(let text, let style):
            Text(styled(text, style)).font(font)
        case .ruby(let base, let reading, let style, let leading, let trailing):
            RubyLayout(overhangLeading: leading, overhangTrailing: trailing) {
                Text(reading)
                    .font(TypeScale.furigana)
                    .foregroundStyle(theme.palette.secondaryText)
                    .fixedSize()
                Text(styled(base, style)).font(font)
            }
        case .link(let label, let url):
            if let url {
                Link(label, destination: url).font(font).foregroundStyle(theme.palette.accent)
            } else {
                Text(label).font(font)
            }
        case .chip(let label):
            Text(label)
                .font(.caption.weight(.semibold))
                .foregroundStyle(theme.palette.secondaryText)
                .padding(.horizontal, 6)
                .padding(.vertical, 2)
                .background(theme.palette.secondaryText.opacity(0.14), in: RoundedRectangle(cornerRadius: 5))
                .padding(.trailing, 4)
                .padding(.bottom, 2)
        case .symbol(let glyph, let label):
            Text(glyph)
                .font(font)
                .foregroundStyle(theme.palette.secondaryText)
                .accessibilityLabel(label)
                .help(label)
        case .lineBreak:
            Color.clear.frame(width: 0, height: 0).layoutValue(key: FlowLineBreak.self, value: true)
        }
    }
}
