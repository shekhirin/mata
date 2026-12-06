import AppKit
import SwiftUI
import MataUI

@main
struct MataApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var delegate

    var body: some Scene {
        let model = delegate.model
        WindowGroup("Mata", id: WindowRequest.Target.main.rawValue) {
            MainWindow()
                .environment(model)
                .mataAppearance(model.preferences.theme)
                .frame(minWidth: 760, minHeight: 480)
        }
        .commands { MataCommands(model: model) }

        Window("Browse", id: WindowRequest.Target.browser.rawValue) {
            BrowserWindow()
                .environment(model)
                .mataAppearance(model.preferences.theme)
        }
        .keyboardShortcut("b", modifiers: [.command, .shift])

        Window("Statistics", id: WindowRequest.Target.stats.rawValue) {
            StatsWindow()
                .environment(model)
                .mataAppearance(model.preferences.theme)
                .frame(minWidth: 520, minHeight: 560)
        }

        Window("Add Note", id: WindowRequest.Target.addNote.rawValue) {
            AddNoteWindow()
                .environment(model)
                .mataAppearance(model.preferences.theme)
        }

        Window("Recently Deleted", id: WindowRequest.Target.deleted.rawValue) {
            DeletedNotesWindow()
                .environment(model)
                .mataAppearance(model.preferences.theme)
        }

        Window("Tags", id: WindowRequest.Target.tags.rawValue) {
            TagsWindow()
                .environment(model)
                .mataAppearance(model.preferences.theme)
        }

        Window("Empty Cards", id: WindowRequest.Target.emptyCards.rawValue) {
            EmptyCardsWindow()
                .environment(model)
                .mataAppearance(model.preferences.theme)
        }

        Window("Duplicates", id: WindowRequest.Target.duplicates.rawValue) {
            DuplicatesWindow()
                .environment(model)
                .mataAppearance(model.preferences.theme)
        }

        Settings {
            SettingsView()
                .environment(model)
        }

        // The menu bar extra keeps AnkiConnect reachable after the last window closes:
        // the app stays alive as long as it is present.
        MenuBarExtra {
            MenuBarContent().environment(model)
        } label: {
            MenuBarLabel().environment(model)
        }
    }
}

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate {
    let model = AppModel()

    func applicationDidFinishLaunching(_ notification: Notification) {
        guard !AppEnvironment.isRunningUnitTests else { return }
        Task { await model.launch() }
    }

    /// Finder "Open With", double-clicked `.apkg`/`.colpkg`, and drops on the Dock icon.
    func application(_ application: NSApplication, open urls: [URL]) {
        Task {
            for url in urls { await model.importPackage(at: url) }
        }
    }

    func applicationDidBecomeActive(_ notification: Notification) {
        Task { await model.retrySyncLoginIfWaiting() }
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        false
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        Task {
            await model.syncAutomatically()
            await model.shutdown()
            sender.reply(toApplicationShouldTerminate: true)
        }
        return .terminateLater
    }
}

struct MataCommands: Commands {
    let model: AppModel
    @Environment(\.openWindow) private var openWindow

    var body: some Commands {
        CommandGroup(after: .newItem) {
            Button("Add Note…") { openWindow(id: WindowRequest.Target.addNote.rawValue) }
                .keyboardShortcut("a", modifiers: [.command, .shift])
            Button("Import…") { ImportPanel.present(model: model) }
                .keyboardShortcut("i", modifiers: [.command, .shift])
        }
        CommandMenu("Collection") {
            Button("Browse") { openWindow(id: WindowRequest.Target.browser.rawValue) }
            Button("Sync Conflicts…") {
                model.reviewingConflicts = true
                openWindow(id: WindowRequest.Target.main.rawValue)
            }
            Button("Recently Deleted…") { openWindow(id: WindowRequest.Target.deleted.rawValue) }
            Button("Tags…") { openWindow(id: WindowRequest.Target.tags.rawValue) }
            Button("Find Duplicates…") { openWindow(id: WindowRequest.Target.duplicates.rawValue) }
            Button("Empty Cards…") { openWindow(id: WindowRequest.Target.emptyCards.rawValue) }
            Button("Sync") { Task { await model.sync() } }
                .keyboardShortcut("y", modifiers: [.command])
                .disabled(!model.isLoggedIn || model.syncPhase.isRunning)
        }
    }
}

/// Picks packages with the open panel; the sandbox grants access to what the user picks.
@MainActor
enum ImportPanel {
    static func present(model: AppModel) {
        let panel = NSOpenPanel()
        panel.allowsMultipleSelection = true
        panel.canChooseDirectories = false
        panel.allowedContentTypes = PackageTypes.all
        panel.message = "Choose Anki packages (.apkg, .colpkg) to import"
        guard panel.runModal() == .OK else { return }
        let urls = panel.urls
        Task {
            for url in urls { await model.importPackage(at: url) }
        }
    }
}
