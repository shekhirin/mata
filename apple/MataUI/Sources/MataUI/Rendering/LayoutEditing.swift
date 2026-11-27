import Foundation

/// The kinds of block a layout editor can add.
public enum LayoutElementKind: String, Sendable, Hashable, CaseIterable, Identifiable {
    case headword, sentence, text, rich, section, pitch, audio, images, frequency, source, cloze, divider, column, row

    public var id: Self { self }

    public var title: String {
        switch self {
        case .headword: "Headword"
        case .sentence: "Sentence"
        case .text: "Text"
        case .rich: "Rich text"
        case .section: "Collapsible section"
        case .pitch: "Pitch accent"
        case .audio: "Audio button"
        case .images: "Images"
        case .frequency: "Frequency badge"
        case .source: "Source footer"
        case .cloze: "Cloze"
        case .divider: "Divider"
        case .column: "Column"
        case .row: "Row"
        }
    }

    public var symbol: String {
        switch self {
        case .headword: "textformat.size.larger"
        case .sentence: "text.quote"
        case .text: "textformat"
        case .rich: "doc.richtext"
        case .section: "chevron.down.square"
        case .pitch: "waveform.path"
        case .audio: "speaker.wave.2"
        case .images: "photo"
        case .frequency: "chart.bar"
        case .source: "book.closed"
        case .cloze: "rectangle.dashed"
        case .divider: "minus"
        case .column: "rectangle.split.1x2"
        case .row: "rectangle.split.2x1"
        }
    }

    /// A new block of this kind reading `field`.
    public func make(field: FieldRef) -> LayoutElement {
        switch self {
        case .headword: .headword(text: field, furigana: nil, furiganaOn: .answer)
        case .sentence: .sentence(text: field, furigana: nil, furiganaOn: .answer, hideTarget: false)
        case .text: .text(field: field, font: .body, tone: .primary, alignment: .center)
        case .rich: .rich(field: field, font: .body)
        case .section: .section(title: field.name, expanded: false, field: field, font: .body)
        case .pitch: .pitch(pitch: field, reading: field)
        case .audio: .audio(field: field)
        case .images: .images(field: field, maxHeight: 240)
        case .frequency: .frequency(rank: field, entries: nil)
        case .source: .source(field: field)
        case .cloze: .cloze(field: field)
        case .divider: .divider
        case .column: .column(alignment: .center, spacing: .m, fill: false, children: [])
        case .row: .row(spacing: .m, children: [])
        }
    }
}

extension LayoutElement {
    public var kind: LayoutElementKind {
        switch self {
        case .headword: .headword
        case .sentence: .sentence
        case .text: .text
        case .rich: .rich
        case .section: .section
        case .pitch: .pitch
        case .audio: .audio
        case .images: .images
        case .frequency: .frequency
        case .source: .source
        case .cloze: .cloze
        case .divider: .divider
        case .column: .column
        case .row: .row
        }
    }

    /// One line describing the block, as the editor lists it.
    public var summary: String {
        let names = referencedFields.map(\.name)
        switch self {
        case .column(_, _, _, let children), .row(_, let children):
            return "\(children.count) block\(children.count == 1 ? "" : "s")"
        case .section(let title, _, let field, _):
            return "\(title) · \(field.name)"
        case .divider:
            return ""
        default:
            return names.joined(separator: " · ")
        }
    }

    /// Returns a copy with container children replaced; leaves are unchanged.
    public func withChildren(_ children: [LayoutNode]) -> LayoutElement {
        switch self {
        case .column(let alignment, let spacing, let fill, _):
            .column(alignment: alignment, spacing: spacing, fill: fill, children: children)
        case .row(let spacing, _):
            .row(spacing: spacing, children: children)
        default:
            self
        }
    }
}

extension TemplateLayout {
    /// A starting layout for a template with no built-in preset: the fields the question
    /// shows as a headword, the rest under the divider. Fields the template never
    /// mentions are left out, as the notetype's own HTML leaves them out.
    public static func starter(for notetype: Notetype, templateIndex: Int) -> TemplateLayout {
        let template = notetype.templates.indices.contains(templateIndex) ? notetype.templates[templateIndex] : nil
        let mentioned = { (format: String?, index: Int) in format?.contains(notetype.fields[index]) ?? false }
        var front = notetype.fields.indices.filter { mentioned(template?.qfmt, $0) }
        if front.isEmpty, !notetype.fields.isEmpty {
            front = [0]
        }
        let back = notetype.fields.indices.filter { !front.contains($0) && mentioned(template?.afmt, $0) }
        var nodes = front.map { LayoutPresets.fieldStack(FieldRef(notetype, $0), font: front.first == $0 ? .headword : .title) }
        if !back.isEmpty {
            nodes.append(LayoutNode(.divider, sides: .answer))
            nodes += back.map { LayoutPresets.fieldStack(FieldRef(notetype, $0), font: .body, sides: .answer) }
        }
        return TemplateLayout(base: NativeLayout(nodes), markup: .rich)
    }
}
