import Foundation

/// Where "Find Audio" looks for a word's pronunciation, in the user's order.
public enum WordAudioSource: Sendable, Hashable, Codable {
    case japanesePod101
    /// A URL template answering with audio; `{term}` and `{reading}` are filled in.
    case url(name: String, template: String)
    /// A URL template answering with Yomitan's `audioSourceList` JSON: the Yomitan Local
    /// Audio Server, or a Mata server.
    case json(name: String, template: String)

    public static let defaults: [WordAudioSource] = [.japanesePod101]

    public var name: String {
        switch self {
        case .japanesePod101: "JapanesePod101"
        case .url(let name, _), .json(let name, _): name
        }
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
