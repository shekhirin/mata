import Foundation
import Testing
@testable import MataUI

/// A `UserDefaults` suite stands in for iCloud; other devices' writes are simulated by
/// writing to it and posting the notification `NSUbiquitousKeyValueStore` would.
@MainActor
@Suite struct SharedSettingsTests {
    private static func suite() -> UserDefaults {
        let name = "MataUITests.shared.\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: name)!
        defaults.removePersistentDomain(forName: name)
        return defaults
    }

    private static func remoteWrite(_ store: UserDefaults, _ values: [String: Any]) {
        for (key, value) in values { store.set(value, forKey: key) }
        NotificationCenter.default.post(
            name: NSUbiquitousKeyValueStore.didChangeExternallyNotification,
            object: store,
            userInfo: [
                NSUbiquitousKeyValueStoreChangeReasonKey: NSUbiquitousKeyValueStoreServerChange,
                NSUbiquitousKeyValueStoreChangedKeysKey: Array(values.keys),
            ]
        )
    }

    @Test func keysRoundTrip() {
        for setting in SharedSetting.preferences + [.syncAccount, .notetypeHTML(1_700_000_000_123)] {
            #expect(SharedSetting(key: setting.key) == setting)
        }
        #expect(SharedSetting(key: "notetype.abc.html") == nil)
        #expect(SharedSetting(key: "ankiConnect.port") == nil)
    }

    @Test func sharedPreferencesWinAndLocalOnesArePublished() {
        let store = Self.suite(), local = Self.suite()
        store.set("dark", forKey: "theme")
        local.set("light", forKey: "theme")
        local.set("four", forKey: "answerButtons")
        let shared = SharedSettings(store: store, scope: .thisDevice)

        let adopted = shared.mirrorPreferences(into: local)

        #expect(adopted == [.theme])
        #expect(local.string(forKey: "theme") == "dark")
        #expect(store.string(forKey: "answerButtons") == "four")
        // Never chosen here, so nothing is published that could override another device.
        #expect(store.object(forKey: "vocabDisplay") == nil)
    }

    @Test func localChangesArePublished() {
        let store = Self.suite(), local = Self.suite()
        let shared = SharedSettings(store: store, scope: .thisDevice)
        shared.mirrorPreferences(into: local)

        local.set("two", forKey: "answerButtons")
        NotificationCenter.default.post(name: UserDefaults.didChangeNotification, object: local)

        #expect(store.string(forKey: "answerButtons") == "two")
    }

    @Test func remoteChangesAreAdoptedAndReported() {
        let store = Self.suite(), local = Self.suite()
        let shared = SharedSettings(store: store, scope: .thisDevice)
        shared.mirrorPreferences(into: local)
        var reported: [Set<SharedSetting>] = []
        shared.start { reported.append($0) }

        Self.remoteWrite(store, ["answerButtons": "two", "notetype.7.html": true])
        // A value this build does not know (a newer build's theme) is not adopted, nor is
        // a setting that no longer exists (older builds' scheduler choice).
        Self.remoteWrite(store, ["theme": "sepia", "scheduler": "fsrs"])
        // Echo of what this device already has: nothing to report.
        Self.remoteWrite(store, ["answerButtons": "two"])

        #expect(local.string(forKey: "answerButtons") == "two")
        #expect(local.object(forKey: "theme") == nil)
        #expect(local.object(forKey: "scheduler") == nil)
        #expect(reported == [[.answerButtons, .notetypeHTML(7)]])
    }

    @Test func vocabTogglesFollowTheUser() {
        let store = Self.suite(), local = Self.suite()
        let shared = SharedSettings(store: store, scope: .thisDevice)
        shared.mirrorPreferences(into: local)
        shared.start { _ in }
        var options = VocabDisplayOptions()
        options.fullDefinitions = true

        Self.remoteWrite(store, ["vocabDisplay": options.rawValue])
        #expect(local.string(forKey: "vocabDisplay").flatMap(VocabDisplayOptions.init(rawValue:)) == options)

        Self.remoteWrite(store, ["vocabDisplay": "not json"])
        #expect(local.string(forKey: "vocabDisplay") == options.rawValue)
    }

    @Test func quotaViolationIsSurfaced() {
        let store = Self.suite()
        let shared = SharedSettings(store: store, scope: .iCloud)
        var reported = 0
        shared.start { _ in reported += 1 }
        NotificationCenter.default.post(
            name: NSUbiquitousKeyValueStore.didChangeExternallyNotification,
            object: store,
            userInfo: [NSUbiquitousKeyValueStoreChangeReasonKey: NSUbiquitousKeyValueStoreQuotaViolationChange]
        )
        #expect(shared.problem != nil)
        #expect(reported == 0)
    }

    @Test func syncAccountRoundTripsAndRejectsGarbage() throws {
        let store = Self.suite()
        let shared = SharedSettings(store: store, scope: .thisDevice)
        #expect(try shared.syncAccount() == nil)
        let account = SyncAccount(endpoint: URL(string: "https://sync.ankiweb.net/")!, username: "me@example.com")
        try shared.setSyncAccount(.signedIn(account))
        #expect(try shared.syncAccount() == .signedIn(account))
        try shared.setSyncAccount(.signedOut)
        #expect(try shared.syncAccount() == .signedOut)
        store.set("not json", forKey: SharedSetting.syncAccount.key)
        #expect(throws: SharedSettings.Failure.unreadableSyncAccount) { try shared.syncAccount() }
    }

    @Test func renderingAdoptsSharedChoicesAndPublishesLocalOnes() async throws {
        let store = Self.suite()
        let shared = SharedSettings(store: store, scope: .thisDevice)
        let client = FakeMataCoreClient(decks: [], notetypes: [Fixtures.kaishi, Fixtures.lapis, Fixtures.basic], cards: [])
        try await client.setNotetypeHTML(Fixtures.lapis.id, true)
        try await client.setNotetypeHTML(Fixtures.basic.id, true)
        shared.setNotetypeHTML(true, for: Fixtures.kaishi.id)
        shared.setNotetypeHTML(false, for: Fixtures.basic.id)
        // Chosen on another device for a notetype this collection does not have yet.
        shared.setNotetypeHTML(true, for: 99)

        let rendering = RenderingSettings(client: client, shared: shared)
        await rendering.load()

        #expect(rendering.loadError == nil)
        #expect(rendering.registry.htmlNotetypes == [Fixtures.kaishi.id, Fixtures.lapis.id])
        #expect(try await client.htmlNotetypes() == [Fixtures.kaishi.id, Fixtures.lapis.id])
        #expect(shared.notetypeHTML == [Fixtures.kaishi.id: true, Fixtures.lapis.id: true, Fixtures.basic.id: false, 99: true])

        try await rendering.setHTML(false, for: Fixtures.lapis.id)
        #expect(shared.notetypeHTML[Fixtures.lapis.id] == false)
    }
}
