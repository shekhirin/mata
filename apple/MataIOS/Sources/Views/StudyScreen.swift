import MataCoreFFIClient
import MataUI
import SwiftUI

struct StudyScreen: View {
    let client: MataCoreFFIClient
    let deck: DeckSummary
    @Environment(AppModel.self) private var app

    var body: some View {
        StudyView(
            deckID: deck.id,
            client: client,
            registry: app.rendering?.registry ?? CardRendererRegistry(),
            feedback: StudyHaptics()
        )
            .navigationTitle(deck.pathComponents.last ?? deck.name)
            .navigationBarTitleDisplayMode(.inline)
            // Leaving the session changes due counts; refresh the deck list.
            .onDisappear { app.collectionChanged() }
    }
}
