import Foundation

/// Which renderer shows a card. Native variants carry resolved field indices so
/// views never look fields up by name at render time.
public enum CardRenderer: Sendable, Hashable {
    case kaishi(KaishiFields)
    case lapis(LapisFields)
    case basic(front: Int, back: Int)
    case cloze(text: Int, extra: Int?)
    /// Anki-compatible `WKWebView` rendering of the template HTML.
    case web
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

extension KaishiFields {
    /// Fields whose text the native view shows (audio/picture fields only name media).
    var displayedFields: [Int?] {
        [word, meaning, reading, furigana, sentence, sentenceReading, sentenceFurigana,
         sentenceMeaning, pitchAccent, notes]
    }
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
    public var frequency: Int?
    public var miscInfo: Int?
    public var isSentenceCard: Int?
    public var isClickCard: Int?
    public var isAudioCard: Int?
    public var isWordAndSentenceCard: Int?
}

/// Picks a renderer per card.
///
/// Matching is by notetype name plus a field signature, never name alone, so a
/// user's renamed or modified notetype falls back to the web renderer rather than
/// a native view that would drop fields. Field names are compared after
/// normalization because published versions of these notetypes differ in
/// spacing ("Word Reading" vs "WordReading").
public struct CardRendererRegistry: Sendable {
    /// Notetypes the user forced onto the web renderer ("Anki Web View" toggle).
    public var webViewNotetypes: Set<NotetypeID>

    public init(webViewNotetypes: Set<NotetypeID> = []) {
        self.webViewNotetypes = webViewNotetypes
    }

    public func renderer(for card: StudyCard) -> CardRenderer {
        let notetype = card.notetype
        if webViewNotetypes.contains(notetype.id) {
            return .web
        }
        let roles = FieldRoles(notetype.fields)
        let name = notetype.name.lowercased()

        // Mining notetypes render natively through `RichHTML` (Yomitan glossaries, HTML
        // ruby, tag chips, examples); only markup it cannot reproduce (scripts, embeds)
        // falls back to the notetype's own web template.
        if let kaishi = roles.kaishi(), name.contains("kaishi") {
            guard isRepresentable(card.fields, kaishi.displayedFields) else { return .web }
            return .kaishi(kaishi)
        }
        if let lapis = roles.lapis(), name.contains("lapis") {
            guard isRepresentable(card.fields, lapis.displayedFields) else { return .web }
            return .lapis(lapis)
        }
        if let text = roles["text"], isCloze(notetype) {
            guard isSimple(card.fields, [text, roles["backextra"]]) else { return .web }
            return .cloze(text: text, extra: roles["backextra"])
        }
        if let basic = basicFields(notetype, roles) {
            guard isSimple(card.fields, [basic.front, basic.back]) else { return .web }
            return .basic(front: basic.front, back: basic.back)
        }
        return .web
    }

    private func isCloze(_ notetype: Notetype) -> Bool {
        notetype.templates.count == 1
            && notetype.templates[0].qfmt.trimmingCharacters(in: .whitespacesAndNewlines) == "{{cloze:Text}}"
    }

    /// Only the stock single-template "Basic": other Basic variants show the back on
    /// the front for reversed cards, which the native view does not model.
    private func basicFields(_ notetype: Notetype, _ roles: FieldRoles) -> (front: Int, back: Int)? {
        guard notetype.fields.count == 2,
              let front = roles["front"], let back = roles["back"],
              notetype.templates.count == 1,
              notetype.templates[0].qfmt.trimmingCharacters(in: .whitespacesAndNewlines) == "{{Front}}"
        else { return nil }
        return (front, back)
    }

    private func isRepresentable(_ fields: [String], _ indices: [Int?]) -> Bool {
        indices.compactMap { $0 }.allSatisfy { $0 < fields.count && RichHTML.isRepresentable(fields[$0]) }
    }

    private func isSimple(_ fields: [String], _ indices: [Int?]) -> Bool {
        indices.compactMap { $0 }.allSatisfy { $0 < fields.count && AnkiFieldText.isSimpleHTML(fields[$0]) }
    }
}

extension LapisFields {
    /// Fields whose text the native view shows (flags, audio and pictures excluded).
    var displayedFields: [Int?] {
        [expression, definition, mainDefinition, reading, furigana, hint, selectionText,
         sentence, sentenceFurigana, pitchPosition, frequency, miscInfo]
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
            frequency: first("frequency", "freqsort"),
            miscInfo: self["miscinfo"],
            isSentenceCard: self["issentencecard"],
            isClickCard: self["isclickcard"],
            isAudioCard: self["isaudiocard"],
            // Lapis renamed "IsWordAndSentenceCard" to "IsHintCard" (word + sentence hint).
            isWordAndSentenceCard: first("iswordandsentencecard", "ishintcard")
        )
    }
}

/// Lapis card variants, chosen by its flag fields (non-empty means set).
public enum LapisCardStyle: Sendable, Hashable {
    case word
    case sentence
    case wordAndSentence
    /// Sentence shown; the target word is revealed on click/tap.
    case click
    case audio

    public init(fields: LapisFields, values: [String]) {
        func isSet(_ index: Int?) -> Bool {
            guard let index, index < values.count else { return false }
            return !AnkiFieldText.plainText(values[index]).isEmpty
        }
        if isSet(fields.isAudioCard) {
            self = .audio
        } else if isSet(fields.isSentenceCard) {
            self = .sentence
        } else if isSet(fields.isClickCard) {
            self = .click
        } else if isSet(fields.isWordAndSentenceCard) {
            self = .wordAndSentence
        } else {
            self = .word
        }
    }
}
