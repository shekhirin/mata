import Foundation
import Testing
import MataUI
@testable import Mata

@Suite struct AnkiConnectConfigurationTests {
    @Test func bindsLoopbackOnly() {
        let config = AnkiConnectConfiguration(enabled: true, port: 8765, allowedOrigins: [])
        #expect(config.bindAddress == "127.0.0.1:8765")
        #expect(config.validate() == nil)
    }

    @Test func rejectsPortsOutsideRange() {
        #expect(AnkiConnectConfiguration(enabled: true, port: 0, allowedOrigins: []).validate() == .portOutOfRange(0))
        #expect(AnkiConnectConfiguration(enabled: true, port: 70_000, allowedOrigins: []).validate() == .portOutOfRange(70_000))
    }

    @Test func acceptsExtensionAndWebOrigins() {
        for origin in ["chrome-extension://likgccmbimhjbgkjambclfkhldnlhbnn", "moz-extension://1234-abcd", "http://localhost:3000"] {
            #expect(AnkiConnectConfiguration.isOrigin(origin), "\(origin)")
        }
    }

    @Test func rejectsNonOrigins() {
        for text in ["localhost", "https://example.com/path", "https://", "*"] {
            #expect(!AnkiConnectConfiguration.isOrigin(text), "\(text)")
        }
        let config = AnkiConnectConfiguration(enabled: true, port: 8765, allowedOrigins: ["https://a.dev", "nope"])
        #expect(config.validate() == .malformedOrigin("nope"))
    }

    @Test func parsesOneOriginPerLine() {
        let parsed = AnkiConnectConfiguration.parseOrigins("  chrome-extension://abc \n\n moz-extension://def\n")
        #expect(parsed == ["chrome-extension://abc", "moz-extension://def"])
    }
}

@MainActor
@Suite struct PreferencesTests {
    private func freshDefaults() -> UserDefaults {
        let name = "MataTests.\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: name)!
        defaults.removePersistentDomain(forName: name)
        return defaults
    }

    @Test func defaultsFavourAnkiConnect() {
        let preferences = Preferences(defaults: freshDefaults())
        #expect(preferences.ankiConnectEnabled)
        #expect(preferences.ankiConnectPort == 8765)
        #expect(preferences.syncMedia)
        #expect(preferences.showsStudyButtons)
        #expect(preferences.syncsAutomatically)
    }

    @Test func persistsChanges() {
        let defaults = freshDefaults()
        let first = Preferences(defaults: defaults)
        first.ankiConnectPort = 9000
        first.ankiConnectAllowedOrigins = ["chrome-extension://abc"]
        first.theme = .dark
        first.showsStudyButtons = false
        first.syncsAutomatically = false
        let second = Preferences(defaults: defaults)
        #expect(!second.showsStudyButtons)
        #expect(!second.syncsAutomatically)
        #expect(second.ankiConnect == AnkiConnectConfiguration(enabled: true, port: 9000, allowedOrigins: ["chrome-extension://abc"]))
        #expect(second.theme == .dark)
    }

    @Test func reloadsWhatAnotherDeviceChose() {
        let defaults = freshDefaults()
        let store = freshDefaults()
        store.set("dark", forKey: SharedSetting.theme.key)
        // Older builds shared a scheduler choice; it is no longer read or adopted.
        store.set("fsrs", forKey: "scheduler")
        let preferences = Preferences(defaults: defaults)
        let shared = SharedSettings(store: store, scope: .thisDevice)

        shared.mirrorPreferences(into: preferences.defaults)
        preferences.reloadShared()

        #expect(preferences.theme == .dark)
        #expect(preferences.defaults.object(forKey: "scheduler") == nil)
        #expect(preferences.answerButtons == .two)
        // Choosing here publishes it for the other devices.
        preferences.answerButtons = .four
        #expect(store.string(forKey: SharedSetting.answerButtons.key) == "four")
    }

    @Test func answerButtonKeyRangeHintsMatchMode() {
        #expect(AnswerButtons.two.keyRangeHint == "1–2")
        #expect(AnswerButtons.four.keyRangeHint == "1–4")
    }
}

@MainActor
@Suite struct AppModelTests {
    @Test func dueCountSumsTopLevelDecksOnly() {
        // Deck counts already include subdecks, so children must not be added again.
        let decks = [
            DeckSummary(id: 1, name: "Japanese", newCount: 5, learnCount: 1, reviewCount: 10),
            DeckSummary(id: 2, name: "Japanese::Kanji", newCount: 3, learnCount: 0, reviewCount: 4),
            DeckSummary(id: 3, name: "Default", newCount: 0, learnCount: 0, reviewCount: 2),
        ]
        #expect(AppModel.dueCount(of: decks) == 18)
    }

    @Test func guiBrowseOpensBrowserWithQuery() {
        let model = AppModel()
        model.handle(.browse(query: "deck:Mining is:new", cardIDs: [1, 2]))
        #expect(model.browserQuery == "deck:Mining is:new")
        #expect(model.windowRequest?.target == .browser)
        #expect(model.browserSearchGeneration == 1)
    }

    @Test func guiAddCardsOpensAddWindowWithTemplate() {
        let model = AppModel()
        model.handle(.addCards(noteID: 42))
        #expect(model.addNoteTemplateID == 42)
        #expect(model.windowRequest?.target == .addNote)
    }

    @Test func errorsAreDescribedAsSentences() {
        #expect(AppModel.describe(MataCoreError.sync("Server answered 405 Not Allowed")) == "Server answered 405 Not Allowed")
        #expect(AppModel.describe(MataCoreError.nothingToUndo) == "Nothing to undo")
        #expect(!AppModel.describe(MataCoreError.storage("disk full")).contains("storage("))
        #expect(AppModel.ankiWebSyncEndpoint == "https://sync.ankiweb.net/")
    }
}

@MainActor
@Suite struct NoteEditorMacTests {
    @Test func prefillPopulatesNewNoteFieldsAndTags() async throws {
        let basic = Notetype(id: 1, name: "Basic", fields: ["Front", "Back"], templates: [])
        let fake = FakeMataCoreClient(
            decks: [DeckSummary(id: 1, name: "Default", newCount: 1, learnCount: 0, reviewCount: 0, cardCount: 1)],
            notetypes: [basic],
            cards: [],
            notes: [Note(id: 42, notetypeID: 1, fields: ["犬", "dog"], tags: ["animal", "n5"])]
        )
        let vm = NoteEditorViewModel(target: .new(notetypeID: nil, deckID: nil), client: fake) { _, _, _, _ in 999 }
        await vm.load()
        await vm.prefill(from: 42)
        #expect(vm.canSave)
        #expect(vm.fields.map { $0.value } == ["犬", "dog"])
        #expect(vm.tagsText == "animal n5")
    }
}
