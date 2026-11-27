import Foundation

/// How one card renders.
public enum CardRenderer: Sendable, Hashable {
    case native(TemplateLayout, source: LayoutSource)
    /// Anki-compatible `WKWebView` rendering of the template HTML.
    case web(WebReason)
}

/// Where a native layout came from.
public enum LayoutSource: Sendable, Hashable {
    case preset(name: String)
    case custom
}

/// Why a card uses its notetype's HTML.
public enum WebReason: Sendable, Hashable {
    /// The user chose the notetype's own HTML for this card type.
    case chosen
    /// Automatic, and no built-in layout matches the notetype.
    case noPreset
    /// This card's `field` holds markup the native layout cannot reproduce.
    case unsupportedMarkup(field: String)
    /// The custom layout reads fields the notetype no longer has.
    case missingFields([String])
}

/// Picks a renderer per card from the user's per-template choices, falling back to
/// built-in presets for templates the user has not configured.
public struct CardRendererRegistry: Sendable {
    public var renderings: [TemplateKey: TemplateRendering]

    public init(renderings: [TemplateKey: TemplateRendering] = [:]) {
        self.renderings = renderings
    }

    /// How a template renders before any card's content is considered.
    public func renderer(for notetype: Notetype, templateIndex: Int) -> CardRenderer {
        let layout: TemplateLayout
        let source: LayoutSource
        switch renderings[TemplateKey(notetypeID: notetype.id, templateIndex: templateIndex)] {
        case .web:
            return .web(.chosen)
        case .native(let custom):
            (layout, source) = (custom, .custom)
        case nil:
            guard let preset = LayoutPresets.preset(for: notetype, templateIndex: templateIndex) else {
                return .web(.noPreset)
            }
            (layout, source) = (preset.layout, .preset(name: preset.name))
        }
        let missing = layout.referencedFields.filter { $0.index(in: notetype) == nil }
        guard missing.isEmpty else { return .web(.missingFields(missing.map(\.name))) }
        return .native(layout, source: source)
    }

    public func renderer(for card: StudyCard) -> CardRenderer {
        switch renderer(for: card.notetype, templateIndex: card.templateIndex) {
        case .web(let reason):
            return .web(reason)
        case .native(let layout, let source):
            // Mining notetypes render natively through `RichHTML` (Yomitan glossaries, HTML
            // ruby, tag chips, examples); only markup it cannot reproduce (scripts, embeds)
            // falls back to the notetype's own HTML, per card.
            let supported: (String) -> Bool = switch layout.markup {
            case .rich: RichHTML.isRepresentable
            case .simple: AnkiFieldText.isSimpleHTML
            }
            for ref in layout.displayedFields {
                if let index = ref.index(in: card.notetype), index < card.fields.count, !supported(card.fields[index]) {
                    return .web(.unsupportedMarkup(field: ref.name))
                }
            }
            return .native(layout, source: source)
        }
    }
}

/// Field roles of the Kaishi 1.5k notetype.
public struct KaishiFields: Sendable, Hashable {
    public var word: Int
    public var meaning: Int
    public var reading: Int?
    public var furigana: Int?
    public var audio: Int?
    public var sentence: Int?
    public var sentenceReading: Int?
    public var sentenceFurigana: Int?
    public var sentenceMeaning: Int?
    public var sentenceAudio: Int?
    public var picture: Int?
    public var pitchAccent: Int?
    public var notes: Int?
}

/// Field roles of the Lapis mining notetype (Yomitan / Hoshi Reader exports).
public struct LapisFields: Sendable, Hashable {
    public var expression: Int
    public var definition: Int
    public var mainDefinition: Int?
    public var reading: Int?
    public var furigana: Int?
    public var audio: Int?
    public var hint: Int?
    public var selectionText: Int?
    public var sentence: Int?
    public var sentenceFurigana: Int?
    public var sentenceAudio: Int?
    public var picture: Int?
    public var definitionPicture: Int?
    public var pitchPosition: Int?
    /// Per-dictionary frequency list (`<ul><li>JPDB: 1234</li>…`).
    public var frequency: Int?
    /// Lapis' single sortable rank ("FreqSort"), shown as the card's frequency badge.
    public var frequencySort: Int?
    public var miscInfo: Int?
    public var isSentenceCard: Int?
    public var isClickCard: Int?
    public var isAudioCard: Int?
    public var isWordAndSentenceCard: Int?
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

    func kaishi() -> KaishiFields? {
        guard let word = self["word"], let meaning = self["wordmeaning"] else { return nil }
        return KaishiFields(
            word: word,
            meaning: meaning,
            reading: self["wordreading"],
            furigana: self["wordfurigana"],
            audio: self["wordaudio"],
            sentence: self["sentence"],
            sentenceReading: self["sentencereading"],
            sentenceFurigana: self["sentencefurigana"],
            sentenceMeaning: self["sentencemeaning"],
            sentenceAudio: self["sentenceaudio"],
            picture: first("picture", "image"),
            pitchAccent: first("pitchaccent", "pitch"),
            notes: self["notes"]
        )
    }

    func lapis() -> LapisFields? {
        guard let expression = self["expression"],
              let definition = first("glossary", "maindefinition")
        else { return nil }
        return LapisFields(
            expression: expression,
            definition: definition,
            mainDefinition: self["maindefinition"],
            reading: self["expressionreading"],
            furigana: self["expressionfurigana"],
            audio: first("expressionaudio", "wordaudio"),
            hint: self["hint"],
            selectionText: self["selectiontext"],
            sentence: self["sentence"],
            sentenceFurigana: self["sentencefurigana"],
            sentenceAudio: self["sentenceaudio"],
            picture: self["picture"],
            definitionPicture: self["definitionpicture"],
            pitchPosition: self["pitchposition"],
            frequency: self["frequency"],
            frequencySort: self["freqsort"],
            miscInfo: self["miscinfo"],
            isSentenceCard: self["issentencecard"],
            isClickCard: self["isclickcard"],
            isAudioCard: self["isaudiocard"],
            // Lapis renamed "IsWordAndSentenceCard" to "IsHintCard" (word + sentence hint).
            isWordAndSentenceCard: first("iswordandsentencecard", "ishintcard")
        )
    }
}

/// What a Lapis card's frequency badge shows: one rank up front, every dictionary's
/// value on request.
public struct LapisFrequency: Sendable, Hashable {
    /// Lapis writes this rank into FreqSort when no dictionary knows the word.
    static let unknownRank = "9999999"

    public var rank: String
    public var entries: [String]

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
