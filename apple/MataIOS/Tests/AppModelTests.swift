import Foundation
import MataUI
import Testing
@testable import Mata

/// Exercises the app model against the real Rust core in a temporary collection.
@MainActor
@Suite struct AppModelTests {
    static func fixture() throws -> Data {
        let bundle = Bundle(for: BundleToken.self)
        let url = try #require(bundle.url(forResource: "uitest-basic", withExtension: "apkg"))
        return try Data(contentsOf: url)
    }

    static func suite() -> UserDefaults {
        UserDefaults(suiteName: "mata-tests-\(UUID().uuidString)")!
    }

    static func testKeychain() -> KeychainStore {
        KeychainStore(service: "com.shekhirin.mata.tests.\(UUID().uuidString)", scope: .thisDevice)
    }

    static func makeModel(
        defaults: UserDefaults? = nil,
        sharedStore: UserDefaults? = nil,
        keychain: KeychainStore? = nil
    ) throws -> (AppModel, URL) {
        let dir = FileManager.default.temporaryDirectory.appending(path: "mata-tests-\(UUID().uuidString)")
        let configuration = LaunchConfiguration(
            collectionDirectory: dir,
            isUITest: false,
            fixturePackage: nil,
            defaults: defaults ?? suite(),
            sharing: .thisDevice,
            sharedStore: sharedStore ?? suite()
        )
        let model = AppModel(configuration: configuration, keychain: keychain ?? testKeychain())
        return (model, dir)
    }

    @Test func launchOpensCollection() async throws {
        let (app, dir) = try Self.makeModel()
        defer { try? FileManager.default.removeItem(at: dir) }
        await app.launch()
        #expect(try await app.client?.decks() != nil)
    }

    /// While the model replays history the deck pages count reviews by calendar and say
    /// so; its end reloads the counts (`countsVersion` keys the deck pages' loads) without
    /// resetting the screens `collectionVersion` rebuilds.
    @Test func historyReplayReloadsCountsWhenItFinishes() async throws {
        let (app, dir) = try Self.makeModel()
        defer { try? FileManager.default.removeItem(at: dir) }
        await app.launch()
        _ = try #require(app.client)
        let counts = app.countsVersion
        let collection = app.collectionVersion

        app.schedulerReplayChanged(.running(replayed: 64, total: 200))
        #expect(app.isReplayingHistory)
        #expect(app.countsVersion == counts, "a running replay has nothing new to show yet")

        app.schedulerReplayChanged(.finished)
        #expect(!app.isReplayingHistory)
        #expect(app.countsVersion == counts + 1)
        #expect(app.collectionVersion == collection)

        app.schedulerReplayChanged(.failed("disk full"))
        #expect(!app.isReplayingHistory)
        #expect(app.countsVersion == counts + 1)
    }

    @Test func importsPackageAndAddsNotes() async throws {
        let (app, dir) = try Self.makeModel()
        defer { try? FileManager.default.removeItem(at: dir) }
        await app.launch()
        let client = try #require(app.client)
        let before = app.collectionVersion

        await app.importPackage(data: try Self.fixture(), filename: "uitest-basic.apkg")
        let result = try #require(app.lastImport)
        #expect(result.succeeded, "\(result.message)")
        #expect(result.message.contains("3 notes"))
        #expect(app.collectionVersion > before)
        let decks = try await client.decks()
        #expect(decks.contains { $0.name == "iOS UI Test" && $0.newCount == 3 }, "\(decks)")

        let adder = try #require(app.noteAdder())
        let basic = try #require(try await client.notetypes().first { $0.name == "Basic" })
        let deck = try #require(decks.first { $0.name == "iOS UI Test" })
        let noteID = try await adder(basic.id, deck.id, ["川", "river"], ["added"])
        let note = try await client.note(id: noteID)
        #expect(note.fields == ["川", "river"])
        #expect(note.tags == ["added"])
    }

    @Test func automaticSyncIsOnUntilTurnedOff() throws {
        let defaults = Self.suite()
        let (app, dir) = try Self.makeModel(defaults: defaults)
        defer { try? FileManager.default.removeItem(at: dir) }
        #expect(app.syncsAutomatically)
        defaults.set(false, forKey: AppModel.autoSyncKey)
        #expect(!app.syncsAutomatically)
    }

    @Test func rejectsNonPackageFiles() async throws {
        let (app, dir) = try Self.makeModel()
        defer { try? FileManager.default.removeItem(at: dir) }
        await app.launch()
        await app.importPackage(data: Data("hello".utf8), filename: "notes.txt")
        #expect(app.lastImport?.succeeded == false)

        await app.importPackage(data: Data("not a zip".utf8), filename: "broken.apkg")
        #expect(app.lastImport?.succeeded == false)
    }

    @Test func loginRejectsNonHTTPURLsWithoutTouchingTheNetwork() async throws {
        let (app, dir) = try Self.makeModel()
        defer { try? FileManager.default.removeItem(at: dir) }
        await app.launch()
        await #expect(throws: MataCoreError.self) {
            try await app.login(endpoint: URL(string: "ftp://example.com")!, username: "u", password: "p")
        }
        #expect(!app.isLoggedIn)
    }
    /// Another device's writes land in the shared store and arrive as iCloud's notification.
    static func remoteWrite(_ store: UserDefaults, _ values: [String: Any]) {
        for (key, value) in values { store.set(value, forKey: key) }
        NotificationCenter.default.post(
            name: NSUbiquitousKeyValueStore.didChangeExternallyNotification,
            object: store,
            userInfo: [NSUbiquitousKeyValueStoreChangedKeysKey: Array(values.keys)]
        )
    }

    @MainActor static func eventually(_ condition: @MainActor () -> Bool) async {
        for _ in 0..<1_000 where !condition() { await Task.yield() }
    }

    @Test func accountFromAnotherDeviceSignsInOnceItsKeyArrives() async throws {
        let store = Self.suite(), keychain = Self.testKeychain()
        defer { try? keychain.deleteAll() }
        let account = SyncAccount(endpoint: try #require(URL(string: "https://sync7.ankiweb.net/")), username: "me@example.com")
        let elsewhere = SharedSettings(store: store, scope: .thisDevice)
        try elsewhere.setSyncAccount(.signedIn(account))
        let (app, dir) = try Self.makeModel(sharedStore: store, keychain: keychain)
        defer { try? FileManager.default.removeItem(at: dir) }

        await app.launch()
        // iCloud Keychain has not delivered the host key yet.
        #expect(app.syncAccount == account)
        #expect(!app.isLoggedIn)

        try keychain.write("hkey", account: account.username)
        await app.restoreSyncAccount()
        #expect(app.isLoggedIn)
        #expect(app.syncEndpoint == account.endpoint)

        // Signing out on this device signs out the others.
        app.logout()
        #expect(try elsewhere.syncAccount() == .signedOut)
        #expect(try keychain.read(account: account.username) == nil)
    }

    @Test func signOutFromAnotherDeviceApplies() async throws {
        let store = Self.suite(), keychain = Self.testKeychain()
        defer { try? keychain.deleteAll() }
        let account = SyncAccount(endpoint: try #require(URL(string: "https://sync.ankiweb.net/")), username: "me")
        try SharedSettings(store: store, scope: .thisDevice).setSyncAccount(.signedIn(account))
        try keychain.write("hkey", account: account.username)
        let (app, dir) = try Self.makeModel(sharedStore: store, keychain: keychain)
        defer { try? FileManager.default.removeItem(at: dir) }
        await app.launch()
        #expect(app.isLoggedIn)

        let encoder = JSONEncoder()
        encoder.outputFormatting = .sortedKeys
        Self.remoteWrite(store, [
            SharedSetting.syncAccount.key: try encoder.encode(SyncAccountState.signedOut),
        ])
        await Self.eventually { !app.isLoggedIn }

        #expect(!app.isLoggedIn)
        #expect(app.syncAccount == nil)
    }
}

@Suite struct SupportTests {
    /// Exercises the real scheduler in the test host: registering a fresh continued-task
    /// identifier per sync must be accepted (a repeated or unpermitted one aborts the app),
    /// and grants must end cleanly whether or not the system ran the task.
    @MainActor
    @Test func applicationGrantsBeginReportAndEnd() {
        for (succeeded, trigger) in [(true, SyncTrigger.user), (false, .user), (true, .automatic)] {
            let lease = BackgroundExecution.application.begin("Syncing", trigger) {}
            lease.report("Connecting…", 0, 1)
            lease.end(succeeded)
            lease.end(succeeded)
        }
    }

    @Test(arguments: [SharingScope.thisDevice, .iCloud])
    func keychainRoundTrip(scope: SharingScope) throws {
        let store = KeychainStore(service: "com.shekhirin.mata.tests.\(UUID().uuidString)", scope: scope)
        #expect(try store.read(account: "me") == nil)
        try store.write("key1", account: "me")
        try store.write("key2", account: "me")
        #expect(try store.read(account: "me") == "key2")
        // Scopes are separate items: a device-only key is not the shared one.
        let other = KeychainStore(service: store.service, scope: scope == .iCloud ? .thisDevice : .iCloud)
        #expect(try other.read(account: "me") == nil)
        try store.delete(account: "me")
        #expect(try store.read(account: "me") == nil)
        try store.delete(account: "me")
        try store.write("key3", account: "you")
        try store.deleteAll()
        #expect(try store.read(account: "you") == nil)
    }
}

private final class BundleToken {}
