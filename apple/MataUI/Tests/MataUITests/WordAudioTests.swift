import Foundation
import Testing
@testable import MataUI

@MainActor
@Suite struct WordAudioTests {
    let clip = WordAudioCandidate(source: "JapanesePod101", label: nil, filename: "mata-audio-ab.mp3", data: Data("ID3".utf8))

    func makeClient(word: String = "猫") async -> FakeMataCoreClient {
        let client = FakeMataCoreClient(
            decks: [DeckSummary(id: 1, name: "Default", newCount: 0, learnCount: 0, reviewCount: 0)],
            notetypes: [Fixtures.basic],
            cards: [],
            notes: [Note(id: 10, notetypeID: Fixtures.basic.id, fields: [word, ""], tags: [])]
        )
        await client.setAudioFields([1], of: Fixtures.basic.id)
        await client.setAudioResults([
            WordAudioSourceResult(source: "JapanesePod101", candidates: [clip], error: nil),
            WordAudioSourceResult(source: "Local", candidates: [], error: "offline"),
        ])
        return client
    }

    @Test func picksAudioIntoTheFieldAndStoresItOnSave() async throws {
        let client = await makeClient()
        let editor = NoteEditorViewModel(target: .existing(10), client: client)
        await editor.load()
        #expect(editor.audioFields == [1])

        // The lookup sees unsaved edits.
        editor.fields[0].value = "犬"
        let picker = try #require(await editor.audioPicker(forField: 1, sources: [.japanesePod101]))
        #expect(picker.term == "犬")
        await picker.search()
        guard case .found(let results) = picker.phase else { Issue.record("no results"); return }
        #expect(results.map(\.source) == ["JapanesePod101", "Local"])
        #expect(results[1].error == "offline")
        #expect(picker.hasCandidates)

        let value = try #require(await picker.choose(clip))
        #expect(value == "[sound:mata-audio-ab.mp3]")
        #expect(await client.storedMedia(named: clip.filename) == clip.data)
        editor.setAudio(value, forField: 1)
        await editor.save()
        #expect(try await client.note(id: 10).fields == ["犬", "[sound:mata-audio-ab.mp3]"])
    }

    @Test func noWordMeansNoLookup() async {
        let client = await makeClient()
        let editor = NoteEditorViewModel(target: .existing(10), client: client)
        await editor.load()
        editor.fields[0].value = "  "
        #expect(await editor.audioPicker(forField: 1, sources: [.japanesePod101]) == nil)
        #expect(editor.lastError != nil)
        #expect(await editor.audioPicker(forField: 0, sources: [.japanesePod101]) == nil)
        #expect(await client.audioLookups.isEmpty)
    }

    @Test func withoutSourcesNothingIsAsked() async throws {
        let client = await makeClient()
        let editor = NoteEditorViewModel(target: .existing(10), client: client)
        await editor.load()
        let picker = try #require(await editor.audioPicker(forField: 1, sources: []))
        await picker.search()
        guard case .failed = picker.phase else { Issue.record("searched without sources"); return }
        #expect(await client.audioLookups.isEmpty)
    }

    @Test func sourcesRoundTripAsOneJSONString() throws {
        let sources = WordAudioSources([
            .json(name: "Local", template: "http://box:5050/?term={term}&reading={reading}"),
            .japanesePod101,
            .url(name: "Mine", template: "https://a.example/{term}.mp3"),
        ])
        #expect(WordAudioSources(rawValue: sources.rawValue) == sources)
        #expect(WordAudioSources(rawValue: "not json") == nil)
        #expect(WordAudioSources().sources == [.japanesePod101])
    }

    @Test func customSourceNeedsANameAnHTTPURLAndAPlaceholder() {
        #expect(WordAudioSource.problem(name: "Local", template: "http://box:5050/?term={term}") == nil)
        #expect(WordAudioSource.problem(name: " ", template: "https://a/{term}") != nil)
        #expect(WordAudioSource.problem(name: "x", template: "file:///{term}") != nil)
        #expect(WordAudioSource.problem(name: "x", template: "https://a/b.mp3") != nil)
    }
}
