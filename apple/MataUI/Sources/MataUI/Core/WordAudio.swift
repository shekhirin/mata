import Foundation

/// Where "Find Audio" looks for a word's pronunciation, in the user's order.
public enum WordAudioSource: Sendable, Hashable, Codable {
    case japanesePod101
    /// A URL template answering with audio; `{term}` and `{reading}` are filled in.
    case url(name: String, template: String)
    /// A URL template answering with Yomitan's `audioSourceList` JSON: the Yomitan Local
    /// Audio Server, or a Mata server.
    case json(name: String, template: String)

    public var name: String {
        switch self {
        case .japanesePod101: "JapanesePod101"
        case .url(let name, _), .json(let name, _): name
        }
    }

    /// The template of a custom source.
    public var template: String? {
        switch self {
        case .japanesePod101: nil
        case .url(_, let template), .json(_, let template): template
        }
    }

    /// Why a custom source would not work, or nil when it can be saved.
    public static func problem(name: String, template: String) -> String? {
        let name = name.trimmingCharacters(in: .whitespaces)
        let template = template.trimmingCharacters(in: .whitespaces)
        if name.isEmpty { return "Give the source a name." }
        guard let scheme = URL(string: template.replacingOccurrences(of: "{term}", with: "x")
            .replacingOccurrences(of: "{reading}", with: "x"))?.scheme?.lowercased(),
              scheme == "https" || scheme == "http" else {
            return "The URL must start with https:// or http://."
        }
        if !template.contains("{term}") && !template.contains("{reading}") {
            return "The URL needs {term} or {reading} where the word goes."
        }
        return nil
    }
}

/// The user's word-audio sources in lookup order, kept by `@AppStorage` as one JSON
/// string under `key` and shared across devices like the other card settings.
public struct WordAudioSources: Sendable, Hashable {
    public static let key = "wordAudioSources"
    public var sources: [WordAudioSource]

    public init(_ sources: [WordAudioSource] = [.japanesePod101]) {
        self.sources = sources
    }
}

extension WordAudioSources: RawRepresentable {
    public init?(rawValue: String) {
        guard let sources = try? JSONDecoder().decode([WordAudioSource].self, from: Data(rawValue.utf8)) else {
            return nil
        }
        self.sources = sources
    }

    public var rawValue: String {
        let encoder = JSONEncoder()
        encoder.outputFormatting = .sortedKeys
        return (try? encoder.encode(sources)).map { String(decoding: $0, as: UTF8.self) } ?? "[]"
    }
}

/// A field that can take the word's pronunciation, and the word it should say (`nil`
/// while the note has no word).
public struct WordAudioTarget: Sendable, Hashable {
    public var fieldIndex: Int
    public var term: String?
    public var reading: String?

    public init(fieldIndex: Int, term: String?, reading: String?) {
        self.fieldIndex = fieldIndex
        self.term = term
        self.reading = reading
    }
}

public struct WordAudioCandidate: Sendable, Hashable, Identifiable {
    public var source: String
    /// The source's own label, e.g. a speaker or dictionary.
    public var label: String?
    /// Content-addressed: the same recording always has the same name.
    public var filename: String
    public var data: Data
    public var id: String { source + "/" + filename }

    public init(source: String, label: String?, filename: String, data: Data) {
        self.source = source
        self.label = label
        self.filename = filename
        self.data = data
    }
}

/// What one source answered: clips (possibly none) or why it could not be asked.
public struct WordAudioSourceResult: Sendable, Hashable, Identifiable {
    public var source: String
    public var candidates: [WordAudioCandidate]
    public var error: String?
    public var id: String { source }

    public init(source: String, candidates: [WordAudioCandidate], error: String?) {
        self.source = source
        self.candidates = candidates
        self.error = error
    }
}

/// Word-audio lookup. Only Mata's own clients implement it; the editor offers "Find Audio"
/// when its client does.
public protocol WordAudioClient: MataCoreClient {
    /// Audio fields of a note of `notetypeID` holding `fields` (unsaved edits included).
    func wordAudioTargets(notetypeID: NotetypeID, fields: [String]) async throws -> [WordAudioTarget]
    /// Asks `sources` in order. A failing source reports its error without hiding the
    /// others' clips.
    func findWordAudio(term: String, reading: String?, sources: [WordAudioSource]) async throws -> [WordAudioSourceResult]
    /// Stores a picked clip in the collection's media (synced like any media file).
    func storeMedia(named filename: String, data: Data) async throws
}
