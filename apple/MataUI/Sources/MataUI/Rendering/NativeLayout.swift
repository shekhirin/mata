import Foundation

/// A note field a layout reads. Anki's stable field id survives renames and reorders;
/// the name is what the user sees and what identifies fields that have no id.
public struct FieldRef: Sendable, Hashable, Codable {
    public var id: Int64?
    public var name: String

    public init(id: Int64?, name: String) {
        self.id = id
        self.name = name
    }

    /// The field at `index` of `notetype`.
    public init(_ notetype: Notetype, _ index: Int) {
        self.init(id: notetype.fieldID(at: index), name: notetype.fields[index])
    }

    /// Where this field sits in `notetype` now, or nil when it was deleted.
    ///
    /// An id that no longer exists means the field is gone even if another field took its
    /// name: binding to the impostor would silently show the wrong content.
    public func index(in notetype: Notetype) -> Int? {
        if let id {
            return notetype.fieldIDs.firstIndex(of: id)
        }
        return notetype.fields.firstIndex(of: name)
    }
}

/// Which card sides a layout node shows on.
public enum SideFilter: String, Sendable, Hashable, Codable, CaseIterable {
    case both
    case question
    case answer

    func includes(_ side: CardSide) -> Bool {
        switch self {
        case .both: true
        case .question: side == .question
        case .answer: side == .answer
        }
    }
}

/// Shows a node only while some fields are filled, or only while all are empty.
public enum LayoutCondition: Sendable, Hashable, Codable {
    case anyFilled([FieldRef])
    case allEmpty([FieldRef])

    var fields: [FieldRef] {
        switch self {
        case .anyFilled(let refs), .allEmpty(let refs): refs
        }
    }
}

public struct LayoutNode: Sendable, Hashable, Codable {
    public var element: LayoutElement
    public var sides: SideFilter
    public var condition: LayoutCondition?

    public init(_ element: LayoutElement, sides: SideFilter = .both, condition: LayoutCondition? = nil) {
        self.element = element
        self.sides = sides
        self.condition = condition
    }
}

/// What a node draws. Leaves read fields; containers arrange their children.
public enum LayoutElement: Sendable, Hashable, Codable {
    case column(alignment: CardAlignment, spacing: CardSpacing, fill: Bool, children: [LayoutNode])
    case row(spacing: CardSpacing, children: [LayoutNode])
    /// The word being learned; its furigana replaces it on `furiganaOn` sides.
    case headword(text: FieldRef, furigana: FieldRef?, furiganaOn: SideFilter)
    /// A sentence with ruby; `hideTarget` blanks the mined word on the question.
    case sentence(text: FieldRef, furigana: FieldRef?, furiganaOn: SideFilter, hideTarget: Bool)
    case text(field: FieldRef, font: CardFont, tone: CardTone, alignment: CardAlignment)
    case rich(field: FieldRef, font: CardFont)
    case section(title: String, expanded: Bool, field: FieldRef, font: CardFont)
    case pitch(pitch: FieldRef, reading: FieldRef)
    case audio(field: FieldRef)
    case images(field: FieldRef, maxHeight: Double)
    case frequency(rank: FieldRef?, entries: FieldRef?)
    case source(field: FieldRef)
    case cloze(field: FieldRef)
    case divider

    public var children: [LayoutNode]? {
        switch self {
        case .column(_, _, _, let children), .row(_, let children): children
        default: nil
        }
    }

    /// Fields whose text this element renders, which must survive native rendering.
    /// Audio and images only name media; conditions only test emptiness.
    var displayedFields: [FieldRef] {
        switch self {
        case .headword(let text, let furigana, _), .sentence(let text, let furigana, _, _):
            [text] + (furigana.map { [$0] } ?? [])
        case .text(let field, _, _, _), .rich(let field, _), .section(_, _, let field, _),
             .source(let field), .cloze(let field):
            [field]
        case .pitch(let pitch, let reading):
            [pitch, reading]
        case .frequency(_, let entries):
            entries.map { [$0] } ?? []
        case .column, .row, .audio, .images, .divider:
            []
        }
    }

    /// Every field this element reads, displayed or not.
    var referencedFields: [FieldRef] {
        switch self {
        case .audio(let field), .images(let field, _):
            [field]
        case .frequency(let rank, let entries):
            [rank, entries].compactMap { $0 }
        default:
            displayedFields
        }
    }
}

/// The blocks of one card side, top to bottom.
public struct NativeLayout: Sendable, Hashable, Codable {
    public var nodes: [LayoutNode]

    public init(_ nodes: [LayoutNode]) {
        self.nodes = nodes
    }
}

/// An alternative layout used while its flag field is filled (Lapis' "IsSentenceCard").
public struct LayoutVariant: Sendable, Hashable, Codable {
    public var name: String
    public var when: FieldRef
    public var layout: NativeLayout

    public init(name: String, when: FieldRef, layout: NativeLayout) {
        self.name = name
        self.when = when
        self.layout = layout
    }
}

/// Which field markup still renders natively; anything else uses the notetype's HTML.
public enum MarkupTolerance: String, Sendable, Hashable, Codable, CaseIterable {
    /// What `RichHTML` reproduces: Yomitan glossaries, lists, tables, ruby.
    case rich
    /// Plain text with simple inline formatting only.
    case simple
}

/// A complete native rendering of one card template.
public struct TemplateLayout: Sendable, Hashable, Codable {
    public var base: NativeLayout
    /// Checked in order; the first whose flag field is filled replaces `base`.
    public var variants: [LayoutVariant]
    public var markup: MarkupTolerance

    public init(base: NativeLayout, variants: [LayoutVariant] = [], markup: MarkupTolerance) {
        self.base = base
        self.variants = variants
        self.markup = markup
    }

    /// Every field the layout reads, in first-use order.
    public var referencedFields: [FieldRef] {
        var seen: [FieldRef] = []
        func visit(_ nodes: [LayoutNode]) {
            for node in nodes {
                for ref in node.element.referencedFields + (node.condition?.fields ?? []) where !seen.contains(ref) {
                    seen.append(ref)
                }
                visit(node.element.children ?? [])
            }
        }
        visit(base.nodes)
        for variant in variants {
            if !seen.contains(variant.when) { seen.append(variant.when) }
            visit(variant.layout.nodes)
        }
        return seen
    }

    var displayedFields: [FieldRef] {
        var out: [FieldRef] = []
        func visit(_ nodes: [LayoutNode]) {
            for node in nodes {
                out += node.element.displayedFields
                visit(node.element.children ?? [])
            }
        }
        visit(base.nodes)
        variants.forEach { visit($0.layout.nodes) }
        return out
    }
}

/// How the user wants one card template rendered. No stored value means automatic: a
/// built-in preset when the notetype matches one, else the notetype's HTML.
public enum TemplateRendering: Sendable, Hashable, Codable {
    case web
    case native(TemplateLayout)
}

/// One card template of one notetype.
public struct TemplateKey: Sendable, Hashable, Codable {
    public var notetypeID: NotetypeID
    public var templateIndex: Int

    public init(notetypeID: NotetypeID, templateIndex: Int) {
        self.notetypeID = notetypeID
        self.templateIndex = templateIndex
    }
}

extension TemplateRendering {
    /// Stored format; bump `version` when the shape changes incompatibly.
    private struct Stored: Codable {
        var version: Int
        var rendering: TemplateRendering
    }

    static let storageVersion = 1

    public func storedJSON() throws -> String {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys]
        let data = try encoder.encode(Stored(version: Self.storageVersion, rendering: self))
        return String(decoding: data, as: UTF8.self)
    }

    public init(storedJSON json: String) throws {
        let stored = try JSONDecoder().decode(Stored.self, from: Data(json.utf8))
        guard stored.version == Self.storageVersion else {
            throw MataCoreError.invalidInput("template rendering version \(stored.version) is not supported")
        }
        self = stored.rendering
    }
}

extension StudyCard {
    /// The template this card renders with: cloze notetypes have one for every cloze.
    var templateIndex: Int {
        notetype.templates.count == 1 ? 0 : ord
    }
}
