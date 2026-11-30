import SwiftUI

/// Loading a review heatmap for a screen.
public enum ReviewActivityLoad: Sendable, Equatable {
    case loading
    case loaded(ReviewActivity)
    case failed(String)
}

/// The review heatmap with today's answers, the streak, and what its colours mean, for a
/// deck or the whole collection.
public struct ReviewActivityView: View {
    public var load: ReviewActivityLoad
    public var height: CGFloat

    public init(load: ReviewActivityLoad, height: CGFloat = 112) {
        self.load = load
        self.height = height
    }

    public var body: some View {
        switch load {
        case .loading:
            ProgressView()
                .frame(maxWidth: .infinity, minHeight: height)
        case .failed(let message):
            Text("Couldn’t load reviews: \(message)")
                .font(.caption)
                .foregroundStyle(.secondary)
        case .loaded(let activity):
            VStack(alignment: .leading, spacing: 8) {
                ReviewHeatmap(activity: activity)
                    .frame(height: height)
                HStack(alignment: .firstTextBaseline) {
                    Text("\(activity.today) today · \(activity.currentStreak)-day streak")
                        .monospacedDigit()
                    Spacer(minLength: 8)
                    legend
                }
                .font(.caption)
                .foregroundStyle(.secondary)
                .lineLimit(1)
                .minimumScaleFactor(0.8)
            }
            .accessibilityElement(children: .contain)
        }
    }

    private var legend: some View {
        HStack(spacing: 8) {
            swatch(ReviewHeatmap.progress(1).color, "Done")
            swatch(ReviewHeatmap.progress(0.5).color, "Partly")
            swatch(ReviewHeatmap.progress(0).color, "One card")
        }
    }

    private func swatch(_ color: Color, _ label: String) -> some View {
        HStack(spacing: 3) {
            RoundedRectangle(cornerRadius: 2).fill(color).frame(width: 8, height: 8)
            Text(label)
        }
    }
}

#Preview {
    let counts = (0..<(53 * 7)).map { day in day % 9 == 4 ? 0 : day % 17 == 3 ? 1 : (day * 37) % 60 }
    let left = (0..<(53 * 7)).map { day -> Int? in day % 5 == 1 || day % 17 == 3 ? (day * 13) % 60 + 1 : 0 }
    let activity = try? ReviewActivity(
        todayStart: .now, rolloverHour: 4, dailyReviews: counts, dailyCardsLeft: left, streakBeforeToday: 12
    )
    return List {
        Section("Activity") { ReviewActivityView(load: activity.map(ReviewActivityLoad.loaded) ?? .loading) }
    }
}
