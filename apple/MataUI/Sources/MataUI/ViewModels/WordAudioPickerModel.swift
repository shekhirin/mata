import Foundation
import Observation

/// "Find Audio" for one field: asks the sources for recordings of the word, plays them,
/// and stores the one the user picks.
@MainActor
@Observable
public final class WordAudioPickerModel {
    public enum Phase: Sendable, Hashable {
        case searching
        case found([WordAudioSourceResult])
        case failed(String)
    }

    public let term: String
    public let reading: String?
    public private(set) var phase: Phase = .searching
    /// A pick being stored; the list is disabled meanwhile.
    public private(set) var storing: WordAudioCandidate.ID?
    public var lastError: String?
    public let player: AudioPlaybackController

    private let client: any WordAudioClient
    private let sources: [WordAudioSource]

    public init(client: any WordAudioClient, term: String, reading: String?, sources: [WordAudioSource]) {
        self.client = client
        self.term = term
        self.reading = reading
        self.sources = sources
        self.player = AudioPlaybackController(client: client)
    }

    /// Whether any source offered a clip.
    public var hasCandidates: Bool {
        guard case .found(let results) = phase else { return false }
        return results.contains { !$0.candidates.isEmpty }
    }

    public func search() async {
        guard !sources.isEmpty else {
            phase = .failed("No audio sources. Add one in Settings ▸ Word Audio.")
            return
        }
        phase = .searching
        do {
            let results = try await client.findWordAudio(term: term, reading: reading, sources: sources)
            phase = .found(results)
            if let first = results.lazy.flatMap(\.candidates).first {
                player.play(first.data, named: first.filename)
            }
        } catch {
            phase = .failed(String(describing: error))
        }
    }

    public func play(_ candidate: WordAudioCandidate) {
        player.play(candidate.data, named: candidate.filename)
    }

    /// Stores the clip in the collection's media and returns the field value to use. The
    /// note itself changes only when the editor saves; an unsaved pick leaves an unused
    /// file that Check Media finds.
    public func choose(_ candidate: WordAudioCandidate) async -> String? {
        storing = candidate.id
        defer { storing = nil }
        do {
            try await client.storeMedia(named: candidate.filename, data: candidate.data)
            player.stop()
            return "[sound:\(candidate.filename)]"
        } catch {
            lastError = String(describing: error)
            return nil
        }
    }
}
