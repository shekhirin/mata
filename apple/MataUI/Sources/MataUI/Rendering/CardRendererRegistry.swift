import Foundation

/// How one card renders.
public enum CardRenderer: Sendable, Hashable {
    /// Mata's vocab view over the note's parsed model.
    case vocab(VocabNote)
    /// Mata's native view, with the built-in layout named `preset`.
    case native(TemplateLayout, preset: String)
    /// Anki-compatible `WKWebView` rendering of the template HTML.
    case web(WebReason)
}

/// Why a card uses its notetype's HTML.
public enum WebReason: Sendable, Hashable {
    /// The user chose the notetype's own HTML.
    case chosen
    /// Mata has no native view for the notetype.
    case noPreset
    /// This card's `field` holds markup the native layout cannot reproduce.
    case unsupportedMarkup(field: String)
    /// The vocab reader recognised the notetype but found no word in this note.
    case unreadable
}

/// Picks a renderer per card: the vocab view for notes the core parsed, a built-in layout
/// for other notetypes Mata recognises, unless the user chose the notetype's own HTML.
public struct CardRendererRegistry: Sendable {
    public var htmlNotetypes: Set<NotetypeID>

    public init(htmlNotetypes: Set<NotetypeID> = []) {
        self.htmlNotetypes = htmlNotetypes
    }

    /// The native view's name for `notetype`, or nil when it only has its HTML.
    public func nativeViewName(for notetype: Notetype) -> String? {
        notetype.vocabKind
            ?? notetype.templates.indices.lazy.compactMap { LayoutPresets.preset(for: notetype, templateIndex: $0)?.name }.first
    }

    public func renderer(for card: StudyCard) -> CardRenderer {
        if htmlNotetypes.contains(card.notetype.id) {
            return .web(.chosen)
        }
        if let vocab = card.vocab {
            return vocab.word.text.isEmpty ? .web(.unreadable) : .vocab(vocab)
        }
        guard let preset = LayoutPresets.preset(for: card.notetype, templateIndex: card.templateIndex) else {
            return .web(.noPreset)
        }
        // Only markup the native layout cannot reproduce falls back to the HTML, per card.
        let supported: (String) -> Bool = switch preset.layout.markup {
        case .rich: RichHTML.isRepresentable
        case .simple: AnkiFieldText.isSimpleHTML
        }
        for ref in preset.layout.displayedFields {
            if let index = ref.index(in: card.notetype), index < card.fields.count, !supported(card.fields[index]) {
                return .web(.unsupportedMarkup(field: ref.name))
            }
        }
        return .native(preset.layout, preset: preset.name)
    }
}


/// Normalized field name → index.
struct FieldRoles {
    private var indices: [String: Int] = [:]

    init(_ fields: [String]) {
        for (index, field) in fields.enumerated() {
            let key = FieldRoles.normalize(field)
            if indices[key] == nil {
                indices[key] = index
            }
        }
    }

    static func normalize(_ name: String) -> String {
        String(name.lowercased().filter { $0.isLetter || $0.isNumber })
    }

    subscript(_ key: String) -> Int? { indices[key] }

    func first(_ keys: String...) -> Int? {
        keys.lazy.compactMap { indices[$0] }.first
    }
}

/// What a Lapis card's frequency badge shows: one rank up front, every dictionary's
/// value on request.
public struct LapisFrequency: Sendable, Hashable {
    /// Lapis writes this rank into FreqSort when no dictionary knows the word.
    static let unknownRank = "9999999"

    public var rank: String
    public var entries: [String]

    init(rank: String, list: [String]) {
        self.rank = rank
        self.entries = list
    }

    /// `rank` is a sortable rank field ("FreqSort"); `entries` a per-dictionary list.
    public init?(rank rankField: String?, entries entriesField: String?) {
        let entries = entriesField.map(RichHTML.listItems) ?? []
        let sorted = rankField.map(RichHTML.plainText)?
            .trimmingCharacters(in: .whitespaces) ?? ""
        let rank: String
        if !sorted.isEmpty, sorted.contains(where: \.isNumber) {
            guard sorted != Self.unknownRank else { return nil }
            rank = sorted
        } else if let first = entries.first, let number = Self.firstNumber(in: first) {
            rank = number
        } else {
            return nil
        }
        self.rank = rank
        self.entries = entries
    }

    /// "JPDBv2㋕: 1234" → "1234": the value after the dictionary name.
    static func firstNumber(in entry: String) -> String? {
        let value = entry.split(separator: ":", maxSplits: 1).last.map(String.init) ?? entry
        let digits = value.drop { !$0.isNumber }.prefix { $0.isNumber }
        return digits.isEmpty ? nil : String(digits)
    }
}
