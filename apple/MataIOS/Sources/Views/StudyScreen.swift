import MataCoreFFIClient
import MataUI
import SwiftUI

struct StudyScreen: View {
    let client: MataCoreFFIClient
    let decks: DeckListViewModel
    let scope: StudyScope
    let title: String
    @Environment(AppModel.self) private var app
    @Environment(\.vocabDisplay) private var display

    var body: some View {
        StudyView(
            scope: scope,
            client: client,
            initialCounts: initialCounts,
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

    /// The counts the page that opened the session showed: its overview, or the deck row's
    /// counts for a subdeck studied from its parent's list.
    private var initialCounts: StudyCounts {
        if let overview = decks.overviews[scope] { return overview.counts }
        guard case .deck(let id) = scope, let deck = decks.deck(id) else { return StudyCounts() }
        return StudyCounts(newCount: deck.newCount, learnCount: deck.learnCount, reviewCount: deck.reviewCount)
    }
}
