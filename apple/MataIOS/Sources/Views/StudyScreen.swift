import MataCoreFFIClient
import MataUI
import SwiftUI

struct StudyScreen: View {
    let client: MataCoreFFIClient
    let scope: StudyScope
    let title: String
    @Environment(AppModel.self) private var app

    var body: some View {
        StudyView(
            scope: scope,
            client: client,
            registry: app.rendering?.registry ?? CardRendererRegistry(),
            feedback: StudyHaptics()
        )
            .navigationTitle(title)
            .navigationBarTitleDisplayMode(.inline)
            // Leaving the session changes due counts; refresh the deck pages.
            .onDisappear { app.collectionChanged() }
    }
}
