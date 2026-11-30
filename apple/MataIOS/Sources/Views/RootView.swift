import MataCoreFFIClient
import MataUI
import SwiftUI

struct RootView: View {
    @Environment(AppModel.self) private var app

    var body: some View {
        switch app.state {
        case .launching:
            ProgressView("Opening collection…")
        case .failed(let message):
            ContentUnavailableView("Mata cannot open your collection", systemImage: "exclamationmark.triangle", description: Text(message))
        case .ready(let client):
            TabView {
                StudyTab(client: client)
                    .tabItem { Label("Study", systemImage: "rectangle.stack") }
                NavigationStack { BrowseScreen(client: client) }
                    .tabItem { Label("Browse", systemImage: "magnifyingglass") }
                NavigationStack { SettingsScreen() }
                    .tabItem { Label("Settings", systemImage: "gearshape") }
                    .badge((app.backup.needsReview == nil ? 0 : 1) + app.layer.conflicts.count)
            }
            .alert(
                app.lastImport?.succeeded == true ? "Import complete" : "Import failed",
                isPresented: Binding(get: { app.lastImport != nil }, set: { if !$0 { app.lastImport = nil } }),
                presenting: app.lastImport
            ) { _ in
                Button("OK") { app.lastImport = nil }
            } message: { result in
                Text("\(result.filename)\n\(result.message)")
            }
        }
    }
}

/// MataUI's browser, re-created whenever the collection changes so results stay fresh.
struct BrowseScreen: View {
    let client: MataCoreFFIClient
    @Environment(AppModel.self) private var app

    var body: some View {
        BrowserView(client: client)
            .id(app.collectionVersion)
            .navigationTitle("Browse")
            .inlineNavigationTitle()
    }
}
