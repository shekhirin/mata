import Foundation

/// The fake's word-audio lookups: scripted answers instead of the network.
struct FakeAudioState {
    /// Audio fields by notetype; the target's word is the note's first field.
    var fields: [NotetypeID: [Int]] = [:]
    var results: [WordAudioSourceResult] = []
    var lookups: [(term: String, reading: String?)] = []
}

extension FakeMataCoreClient: WordAudioClient {
    // MARK: Test setup

    public func setAudioFields(_ indices: [Int], of notetypeID: NotetypeID) { layer.audio.fields[notetypeID] = indices }
    public func setAudioResults(_ results: [WordAudioSourceResult]) { layer.audio.results = results }
    public var audioLookups: [(term: String, reading: String?)] { layer.audio.lookups }
    public func storedMedia(named filename: String) -> Data? { media[filename] }

    // MARK: WordAudioClient

    public func wordAudioTargets(notetypeID: NotetypeID, fields: [String]) async throws -> [WordAudioTarget] {
        let word = fields.first?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        return (layer.audio.fields[notetypeID] ?? []).map {
            WordAudioTarget(fieldIndex: $0, term: word.isEmpty ? nil : word, reading: nil)
        }
    }

    public func findWordAudio(term: String, reading: String?, sources: [WordAudioSource]) async throws -> [WordAudioSourceResult] {
        layer.audio.lookups.append((term, reading))
        return layer.audio.results
    }

    public func storeMedia(named filename: String, data: Data) async throws {
        guard MediaURL.isValidFilename(filename) else { throw MataCoreError.invalidInput("unsafe media filename") }
        media[filename] = data
    }
}
