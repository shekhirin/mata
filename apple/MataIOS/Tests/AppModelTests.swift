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

    static func makeModel(models: ModelLocator, defaults: UserDefaults? = nil) throws -> (AppModel, URL) {
        let dir = FileManager.default.temporaryDirectory.appending(path: "mata-tests-\(UUID().uuidString)")
        let suite = "mata-tests-\(UUID().uuidString)"
        let configuration = LaunchConfiguration(
            collectionDirectory: dir,
            isUITest: false,
            fixturePackage: nil,
            defaults: defaults ?? UserDefaults(suiteName: suite)!
        )
        let model = AppModel(
            configuration: configuration,
            keychain: KeychainStore(service: "com.shekhirin.mata.tests.\(UUID().uuidString)"),
            models: models
        )
        return (model, dir)
    }

    @Test func missingModelFallsBackToFSRSWithNotice() async throws {
        let (app, dir) = try Self.makeModel(models: ModelLocator(root: nil))
        defer { try? FileManager.default.removeItem(at: dir) }
        await app.launch()
        #expect(app.client != nil)
        #expect(app.schedulerChoice == .rwkvInstant)
        guard case .unavailable(let message) = app.modelStatus else {
            Issue.record("expected unavailable, got \(app.modelStatus)")
            return
        }
        #expect(message.contains("SM98"))
        #expect(await app.client?.scheduler == .fsrs)

        await app.selectScheduler(.fsrs)
        #expect(app.modelStatus == .notNeeded)
        #expect(SchedulerChoice.stored(in: app.configuration.defaults) == .fsrs)
    }

    @Test func bundledModelLoadsWhenPresent() async throws {
        // The app target bundles the models at build time when the anki-rwkv checkout
        // exists; without it this test documents the fallback instead.
        let locator = ModelLocator.bundled
        let (app, dir) = try Self.makeModel(models: locator)
        defer { try? FileManager.default.removeItem(at: dir) }
        await app.launch()
        if locator.bundle(named: "sm98") == nil {
            guard case .unavailable = app.modelStatus else { Issue.record("expected fallback"); return }
            return
        }
        guard case .loaded(let label, _) = app.modelStatus else {
            Issue.record("expected loaded model, got \(app.modelStatus)")
            return
        }
        #expect(!label.isEmpty)
        #expect(await app.client?.scheduler == .rwkvInstant)

        await app.selectScheduler(.rwkvCurve)
        guard case .loaded = app.modelStatus else { Issue.record("expected SM92 loaded, got \(app.modelStatus)"); return }
        #expect(await app.client?.scheduler == .rwkvCurve)
    }

    @Test func importsPackageAndAddsNotes() async throws {
        let (app, dir) = try Self.makeModel(models: ModelLocator(root: nil))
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

    @Test func rejectsNonPackageFiles() async throws {
        let (app, dir) = try Self.makeModel(models: ModelLocator(root: nil))
        defer { try? FileManager.default.removeItem(at: dir) }
        await app.launch()
        await app.importPackage(data: Data("hello".utf8), filename: "notes.txt")
        #expect(app.lastImport?.succeeded == false)

        await app.importPackage(data: Data("not a zip".utf8), filename: "broken.apkg")
        #expect(app.lastImport?.succeeded == false)
    }

    @Test func loginRejectsNonHTTPURLsWithoutTouchingTheNetwork() async throws {
        let (app, dir) = try Self.makeModel(models: ModelLocator(root: nil))
        defer { try? FileManager.default.removeItem(at: dir) }
        await app.launch()
        await #expect(throws: MataCoreError.self) {
            try await app.login(endpoint: URL(string: "ftp://example.com")!, username: "u", password: "p")
        }
        #expect(!app.isLoggedIn)
    }
}

@Suite struct SupportTests {
    /// Exercises the real scheduler in the test host: registering a fresh continued-task
    /// identifier per sync must be accepted (a repeated or unpermitted one aborts the app),
    /// and grants must end cleanly whether or not the system ran the task.
    @MainActor
    @Test func applicationGrantsBeginReportAndEnd() {
        for succeeded in [true, false] {
            let lease = BackgroundExecution.application.begin("Syncing") {}
            lease.report("Connecting…", 0, 1)
            lease.end(succeeded)
            lease.end(succeeded)
        }
    }

    @Test func schedulerChoiceDefaultsToInstantAndPersists() {
        let defaults = UserDefaults(suiteName: "mata-tests-\(UUID().uuidString)")!
        #expect(SchedulerChoice.stored(in: defaults) == .rwkvInstant)
        SchedulerChoice.rwkvCurve.store(in: defaults)
        #expect(SchedulerChoice.stored(in: defaults) == .rwkvCurve)
        defaults.set("bogus", forKey: SchedulerChoice.defaultsKey)
        #expect(SchedulerChoice.stored(in: defaults) == .rwkvInstant)
        #expect(SchedulerChoice.rwkvInstant.modelName == "sm98")
        #expect(SchedulerChoice.rwkvCurve.modelName == "sm92")
        #expect(SchedulerChoice.fsrs.modelName == nil)
    }

    @Test func keychainRoundTrip() throws {
        let store = KeychainStore(service: "com.shekhirin.mata.tests.\(UUID().uuidString)")
        #expect(try store.read(account: "https://a") == nil)
        try store.write("key1", account: "https://a")
        try store.write("key2", account: "https://a")
        #expect(try store.read(account: "https://a") == "key2")
        try store.delete(account: "https://a")
        #expect(try store.read(account: "https://a") == nil)
        try store.delete(account: "https://a")
    }

    @MainActor
    @Test func movedSyncEndpointCarriesTheHostKey() throws {
        let store = KeychainStore(service: "com.shekhirin.mata.tests.\(UUID().uuidString)")
        let defaults = UserDefaults(suiteName: "mata-tests-\(UUID().uuidString)")!
        let entry = try #require(URL(string: "https://sync.ankiweb.net/"))
        let home = try #require(URL(string: "https://sync7.ankiweb.net/"))
        try store.write("hkey", account: entry.absoluteString)
        defer { try? store.delete(account: home.absoluteString) }

        #expect(try AppModel.moveSyncAccount(from: entry, to: entry, keychain: store, defaults: defaults) == false)
        #expect(try AppModel.moveSyncAccount(from: entry, to: home, keychain: store, defaults: defaults))
        #expect(try store.read(account: home.absoluteString) == "hkey")
        #expect(try store.read(account: entry.absoluteString) == nil)
        #expect(defaults.url(forKey: "syncEndpoint") == home)
        // Nothing to move without a stored key.
        #expect(try AppModel.moveSyncAccount(from: entry, to: home, keychain: store, defaults: defaults) == false)
    }

    @Test func modelLocatorRequiresManifest() throws {
        let root = FileManager.default.temporaryDirectory.appending(path: "models-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: root) }
        try FileManager.default.createDirectory(at: root.appending(path: "sm98"), withIntermediateDirectories: true)
        let locator = ModelLocator(root: root)
        #expect(locator.bundle(named: "sm98") == nil)
        try Data("{}".utf8).write(to: root.appending(path: "sm98/manifest.json"))
        #expect(locator.bundle(named: "sm98") != nil)
        #expect(locator.bundle(named: "sm92") == nil)
    }
}

private final class BundleToken {}
