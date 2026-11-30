import Foundation
import MataCore
import MataUI

extension MataCoreFFIClient: WordAudioClient {
    public func wordAudioTargets(notetypeID: NotetypeID, fields: [String]) async throws -> [MataUI.WordAudioTarget] {
        try await mapped { try await collection.wordAudioTargets(notetypeId: notetypeID, fields: fields) }.map {
            MataUI.WordAudioTarget(fieldIndex: Int($0.fieldOrd), term: $0.term, reading: $0.reading)
        }
    }

    public func findWordAudio(
        term: String, reading: String?, sources: [WordAudioSource]
    ) async throws -> [WordAudioSourceResult] {
        let found = try await mapped {
            try await MataCore.findWordAudio(
                sources: sources.map(Self.audioSource), term: term, reading: reading, fetch: audioFetch
            )
        }
        return found.map { result in
            WordAudioSourceResult(
                source: result.source,
                candidates: result.candidates.map {
                    WordAudioCandidate(source: $0.source, label: $0.label, filename: $0.filename, data: $0.data)
                },
                error: result.error
            )
        }
    }

    public func storeMedia(named filename: String, data: Data) async throws {
        try await mapped { try await collection.storeMedia(filename: filename, data: data) }
    }

    static func audioSource(_ source: WordAudioSource) -> AudioSourceConfig {
        switch source {
        case .japanesePod101: .japanesePod101
        case .url(let name, let template): .url(name: name, template: template)
        case .json(let name, let template): .json(name: name, template: template)
        }
    }
}
