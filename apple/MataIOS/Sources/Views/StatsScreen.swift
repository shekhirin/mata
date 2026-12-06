import MataCoreFFIClient
import MataUI
import SwiftUI

/// Statistics pushed from Today or a deck page, starting on that page's scope.
struct StatsScreen: View {
    let client: MataCoreFFIClient
    let decks: [DeckSummary]
    @State private var scope: StudyScope
    @Environment(AppModel.self) private var app

    init(client: MataCoreFFIClient, decks: [DeckSummary], scope: StudyScope) {
        self.client = client
        self.decks = decks
        self._scope = State(initialValue: scope)
    }

    var body: some View {
        StatsView(
            decks: decks,
            scope: $scope,
            loadActivity: { [client] scope in try await client.reviewActivity(scope, days: StatsView.activityDays) },
            loadDay: { [client] scope, daysAgo in try await client.studyDay(scope, daysAgo: daysAgo) },
            describe: { SyncCoordinator.describe($0) }
        )
        // A sync or an answer elsewhere changes what the charts show.
        .id(app.collectionVersion)
        .navigationTitle("Statistics")
        .inlineNavigationTitle()
    }
}
