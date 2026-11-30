import Foundation
import MataUI

/// Where the collection lives and how the app was launched.
///
/// UI tests launch with `MATA_UITEST=1`, which moves the collection to a throwaway
/// directory (wiped at launch) and may hand in a package to import, so tests never touch
/// a real collection, the user's iCloud settings, or the system Files picker.
struct LaunchConfiguration {
    var collectionDirectory: URL
    var isUITest: Bool
    /// `.apkg` bytes to import at launch (UI tests only).
    var fixturePackage: Data?
    var defaults: UserDefaults
    /// Where the widgets read what they draw; `nil` keeps tests off the real snapshot.
    var widgetSnapshotStore: WidgetSnapshotStore? = nil
    /// Whether settings and the sync host key follow the user through iCloud.
    var sharing: SharingScope
    /// Where settings shared across devices live (`sharing` decides which store).
    var sharedStore: any SettingsStore

    static func current(processInfo: ProcessInfo = .processInfo) throws -> LaunchConfiguration {
        let env = processInfo.environment
        let fileManager = FileManager.default
        if env["MATA_UITEST"] == "1" {
            let dir = fileManager.temporaryDirectory.appending(path: "MataUITest", directoryHint: .isDirectory)
            try? fileManager.removeItem(at: dir)
            try fileManager.createDirectory(at: dir, withIntermediateDirectories: true)
            let fixture = env["MATA_UITEST_IMPORT_B64"].flatMap { Data(base64Encoded: $0) }
            // `@AppStorage` keeps preferences in the standard defaults whatever the suite,
            // so a setting one test changed would greet the next: start from defaults.
            for setting in SharedSetting.preferences {
                UserDefaults.standard.removeObject(forKey: setting.key)
            }
            return LaunchConfiguration(
                collectionDirectory: dir.appending(path: "collection", directoryHint: .isDirectory),
                isUITest: true,
                fixturePackage: fixture,
                defaults: wipedSuite("com.shekhirin.mata.uitest"),
                sharing: .thisDevice,
                sharedStore: wipedSuite("com.shekhirin.mata.uitest.shared")
            )
        }
        let support = try fileManager.url(
            for: .applicationSupportDirectory, in: .userDomainMask, appropriateFor: nil, create: true
        )
        let dir = support.appending(path: "Mata/collection", directoryHint: .isDirectory)
        try fileManager.createDirectory(at: dir, withIntermediateDirectories: true)
        let sharing = SharingScope.ofBuild()
        let store: any SettingsStore = switch sharing {
        case .iCloud: NSUbiquitousKeyValueStore.default
        case .thisDevice: UserDefaults(suiteName: "com.shekhirin.mata.shared") ?? .standard
        }
        return LaunchConfiguration(
            collectionDirectory: dir, isUITest: false, fixturePackage: nil,
            defaults: .standard, widgetSnapshotStore: .shared, sharing: sharing, sharedStore: store
        )
    }

    private static func wipedSuite(_ name: String) -> UserDefaults {
        let defaults = UserDefaults(suiteName: name) ?? .standard
        defaults.removePersistentDomain(forName: name)
        return defaults
    }
}
