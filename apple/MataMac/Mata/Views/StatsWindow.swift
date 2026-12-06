import MataUI
import SwiftUI

/// The Statistics window: a study day's chart and the heatmap for the collection or a deck.
struct StatsWindow: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        @Bindable var model = model
        if let client = model.client {
            StatsView(
                decks: model.decks,
                scope: $model.statsScope,
                loadActivity: { scope in try await client.reviewActivity(scope, days: StatsView.activityDays) },
                loadDay: { scope, daysAgo in try await client.studyDay(scope, daysAgo: daysAgo) },
                describe: { AppModel.describe($0) }
            )
            // The decks' counts change with every answer and sync, and so may the history.
            .id(model.decks)
        } else {
            ProgressView("Opening collection…")
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }
}
