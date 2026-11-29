import MataCoreFFIClient
import MataUI
import SwiftUI

struct StudyScreen: View {
    let client: MataCoreFFIClient
    let scope: StudyScope
    let title: String
    @Environment(AppModel.self) private var app
    @Environment(\.vocabDisplay) private var display

    var body: some View {
        StudyView(
            scope: scope,
            client: client,
            registry: app.rendering?.registry ?? CardRendererRegistry(),
            feedback: StudyHaptics()
        )
            .navigationTitle(display.deckName ? title : "")
            .navigationBarTitleDisplayMode(.inline)
            // A session is full-screen: the tab bar would cover the end of long answers.
            .toolbar(.hidden, for: .tabBar)
            // Leaving the session changes due counts; refresh the deck pages.
            .onDisappear {
                app.collectionChanged()
                app.syncAutomatically()
            }
    }
}
