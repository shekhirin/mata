import MataUI
import SwiftUI

@main
struct MataApp: App {
    @State private var app: AppModel?
    @State private var launchError: String?
    @AppStorage("theme") private var theme: Appearance = .system
    @AppStorage("answerButtons") private var answerButtons: AnswerButtons = .two
    @AppStorage("studyButtons") private var showsStudyButtons = true
    @AppStorage("vocabDisplay") private var vocabDisplay = VocabDisplayOptions()
    @Environment(\.scenePhase) private var scenePhase
    /// Opening the app again means coming back from the background, not every return to
    /// `.active` (Control Center and system alerts only pass through `.inactive`).
    @State private var wasBackgrounded = false

    init() {
        do {
            _app = State(initialValue: AppModel(configuration: try .current()))
        } catch {
            _launchError = State(initialValue: "Could not prepare storage: \(error.localizedDescription)")
        }
    }

    var body: some Scene {
        WindowGroup {
            Group {
                if let app {
                    RootView()
                        .environment(app)
                        .task { await app.launch() }
                        .onOpenURL { url in Task { await app.importPackage(at: url) } }
                        .onChange(of: scenePhase) { _, phase in
                            if phase == .background {
                                wasBackgrounded = true
                                Task { await app.refreshWidgets() }
                                app.syncAutomatically()
                            }
                            guard phase == .active else { return }
                            Task { await app.refreshTimeZone() }
                            Task { await app.sync?.resumeIfInterrupted() }
                            if wasBackgrounded {
                                wasBackgrounded = false
                                app.syncAutomatically()
                            }
                            // The host key may have arrived through iCloud Keychain meanwhile.
                            if !app.isLoggedIn { Task { await app.restoreSyncAccount() } }
                        }
                } else {
                    ContentUnavailableView("Mata cannot start", systemImage: "exclamationmark.triangle", description: Text(launchError ?? ""))
                }
            }
            .mataAppearance(theme)
            .environment(\.answerButtons, answerButtons)
            .environment(\.showsStudyButtons, showsStudyButtons)
            .environment(\.vocabDisplay, vocabDisplay)
        }
    }
}
