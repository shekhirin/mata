import Foundation
import MataUI

/// Where the app keeps its data and how it was launched.
struct AppEnvironment: Sendable {
    /// The collection directory (Anki SQLite, `mata_state.db`, media folder).
    var collectionDirectory: URL
    /// Bundled anki-rwkv models (`<Resources>/Models/<name>`), when the build bundled them.
    var modelsDirectory: URL?
    /// Synthetic deck to import at launch (UI tests only).
    var seedPackage: Data?
    /// UI tests pin FSRS so they do not depend on bundled weights, and run without
    /// AnkiConnect/sync so they never touch port 8765 or the user's Keychain.
    var isUITest: Bool
    /// Whether settings and the sync host key follow the user through iCloud.
    var sharing: SharingScope

    /// Under XCTest the host app must stay inert: unit tests build their own services.
    static var isRunningUnitTests: Bool {
        ProcessInfo.processInfo.environment["XCTestConfigurationFilePath"] != nil
    }

    static func current(bundle: Bundle = .main, fileManager: FileManager = .default) throws -> AppEnvironment {
        let environment = ProcessInfo.processInfo.environment
        let isUITest = environment[UITestLaunch.flag] == "1"
        // Inside the sandbox this resolves to the app container's Application Support.
        let support = try fileManager.url(
            for: .applicationSupportDirectory, in: .userDomainMask, appropriateFor: nil, create: true
        )
        let root = support.appending(path: "Mata", directoryHint: .isDirectory)
        let collection: URL
        if isUITest {
            // A fresh collection per UI-test launch keeps runs independent.
            collection = root.appending(path: "UITest", directoryHint: .isDirectory)
            try? fileManager.removeItem(at: collection)
        } else {
            collection = root.appending(path: "Collection", directoryHint: .isDirectory)
        }
        try fileManager.createDirectory(at: collection, withIntermediateDirectories: true)

        let models = bundle.resourceURL?.appending(path: "Models", directoryHint: .isDirectory)
        let seed = environment[UITestLaunch.seedPackage].flatMap { Data(base64Encoded: $0) }
        return AppEnvironment(
            collectionDirectory: collection,
            modelsDirectory: models.flatMap { fileManager.fileExists(atPath: $0.path(percentEncoded: false)) ? $0 : nil },
            seedPackage: seed,
            isUITest: isUITest,
            // UI tests must never read or write the user's iCloud settings.
            sharing: isUITest ? .thisDevice : SharingScope.ofBuild(bundle)
        )
    }

    /// Where settings shared across devices live: iCloud, or (ad-hoc signed Debug builds,
    /// UI tests) a suite on this Mac. UI tests start from an empty one.
    func makeSharedStore() -> any SettingsStore {
        switch sharing {
        case .iCloud:
            return NSUbiquitousKeyValueStore.default
        case .thisDevice:
            let name = isUITest ? "com.shekhirin.mata.uitest.shared" : "com.shekhirin.mata.shared"
            let suite = UserDefaults(suiteName: name) ?? .standard
            if isUITest { suite.removePersistentDomain(forName: name) }
            return suite
        }
    }
}

/// Launch-environment contract shared with `MataUITests`.
enum UITestLaunch {
    static let flag = "MATA_UI_TEST"
    /// Base64 `.apkg` bytes: the sandbox cannot read the test bundle, so the deck travels
    /// in the environment and is imported through the normal import path.
    static let seedPackage = "MATA_UI_TEST_SEED_APKG"
}

/// The anki-rwkv bundle each RWKV mode loads. SM98 is anki-rwkv's instant-only default;
/// SM92 carries the forgetting-curve head Curve mode needs.
enum ModelCatalog {
    static func modelName(for mode: SchedulingMode) -> String? {
        switch mode {
        case .rwkvInstant: "sm98"
        case .rwkvCurve: "sm92"
        case .fsrs: nil
        }
    }
}
