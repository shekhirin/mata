import Foundation

/// Mirrors `mata_core::vocab::VocabNote`: a Japanese vocabulary note parsed by the core,
/// whatever notetype stored it. Decoded from `RenderedCard.vocab_json`.
public struct VocabNote: Sendable, Hashable, Codable {
    public var kind: VocabCardKind
    public var word: VocabWord
    public var definitions: VocabDefinitions
    public var sentence: VocabSentence?
    public var frequency: VocabFrequency?
    public var pictures: [String]
    public var source: VocabSource?
    public var notes: String?
    public var unparsed: [VocabUnparsed]

    /// The core writes snake_case keys.
    public static func decode(json: String) throws -> VocabNote {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(VocabNote.self, from: Data(json.utf8))
    }
}

public enum VocabCardKind: String, Sendable, Hashable, Codable {
    case word
    case wordAndSentence = "word_and_sentence"
    case sentence
    case click
    case audio
}

public struct VocabRuby: Sendable, Hashable, Codable {
    public var base: String
    public var reading: String?
    public var target: Bool

    public init(base: String, reading: String? = nil, target: Bool = false) {
        self.base = base
        self.reading = reading
        self.target = target
    }
}

public struct VocabWord: Sendable, Hashable, Codable {
    public var text: String
    public var reading: String?
    public var furigana: [VocabRuby]
    public var pitch: [VocabPitch]
    public var pitchNotes: String?
    public var audio: [String]
}

public struct VocabPitch: Sendable, Hashable, Codable {
    public var morae: [String]
    public var high: [Bool]
    /// 1-based morae after which pitch falls; empty is heiban.
    public var drops: [UInt32]
}

public struct VocabDefinitions: Sendable, Hashable, Codable {
    public var summary: String?
    public var entries: [VocabDictionaryEntry]
}

public struct VocabDictionaryEntry: Sendable, Hashable, Codable {
    public var dictionary: String
    public var tags: [String]
    public var groups: [VocabSenseGroup]
    public var forms: [VocabForm]
    public var attribution: [VocabLink]
}

public struct VocabSenseGroup: Sendable, Hashable, Codable {
    public var partsOfSpeech: [VocabTag]
    public var restrictions: [String]
    public var senses: [VocabSense]
}

public struct VocabTag: Sendable, Hashable, Codable {
    public var code: String?
    public var label: String
    public var description: String?
}

public struct VocabSense: Sendable, Hashable, Codable {
    public var tags: [VocabTag]
    public var restrictions: [String]
    public var glosses: [String]
    public var info: [VocabSenseInfo]
    public var examples: [VocabExample]
    public var references: [VocabReference]
}

public struct VocabSenseInfo: Sendable, Hashable, Codable {
    public var label: String
    public var text: String
}

public struct VocabExample: Sendable, Hashable, Codable {
    public var japanese: [VocabRuby]
    public var translation: String
}

public struct VocabReference: Sendable, Hashable, Codable {
    public enum Kind: String, Sendable, Hashable, Codable {
        case seeAlso = "see_also"
        case antonym
    }

    public var kind: Kind
    public var word: String
    public var gloss: String?
}

public struct VocabForm: Sendable, Hashable, Codable {
    public var text: String
    public var reading: String
    public var status: String
}

public struct VocabLink: Sendable, Hashable, Codable {
    public var label: String
    public var url: String?
}

public struct VocabSentence: Sendable, Hashable, Codable {
    public var text: [VocabRuby]
    public var translation: String?
    public var audio: [String]
}

public struct VocabFrequency: Sendable, Hashable, Codable {
    public var rank: UInt32?
    public var entries: [VocabFrequencyEntry]
}

public struct VocabFrequencyEntry: Sendable, Hashable, Codable {
    public var dictionary: String
    public var value: String
}

public struct VocabSource: Sendable, Hashable, Codable {
    public enum Kind: String, Sendable, Hashable, Codable {
        case video, book, post, web, text
    }

    public var kind: Kind
    public var label: String
    public var url: String?
}

public struct VocabUnparsed: Sendable, Hashable, Codable {
    public var field: String
    public var what: String
}
