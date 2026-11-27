import MataUI
import SwiftUI

@main
struct MataApp: App {
    @State private var app: AppModel?
    @State private var launchError: String?
    @AppStorage("theme") private var theme: MataTheme = .light
    @AppStorage("answerButtons") private var answerButtons: AnswerButtons = .two
    @Environment(\.scenePhase) private var scenePhase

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
                            if phase == .active { Task { await app.refreshTimeZone() } }
                        }
                } else {
                    ContentUnavailableView("Mata cannot start", systemImage: "exclamationmark.triangle", description: Text(launchError ?? ""))
                }
            }
            .mataTheme(theme)
            .environment(\.answerButtons, answerButtons)
            .preferredColorScheme(theme.colorScheme)
        }
    }
}
