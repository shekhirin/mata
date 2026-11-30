import SwiftUI

/// Loading a review heatmap for a screen.
public enum ReviewActivityLoad: Sendable, Equatable {
    case loading
    case loaded(ReviewActivity)
    case failed(String)
}

/// The review heatmap with today's answers, the streak, and what its colours mean, for a
/// deck or the whole collection. Hovering or tapping a day shows its numbers instead.
public struct ReviewActivityView: View {
    public var load: ReviewActivityLoad
    public var height: CGFloat

    @State private var picked: Int?
    @Environment(\.calendar) private var calendar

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
                ReviewHeatmap(activity: activity, selection: $picked)
                    .frame(height: height)
                HStack(alignment: .firstTextBaseline) {
                    caption(activity)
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

    private func caption(_ activity: ReviewActivity) -> Text {
        guard let picked, let day = try? activity.day(daysAgo: picked, in: calendar) else {
            return Text("\(activity.today) today · \(activity.currentStreak)-day streak")
        }
        let date = Text(day.start, format: .dateTime.weekday(.abbreviated).day().month(.abbreviated).year())
        let reviews = Text(day.reviews == 1 ? "1 review" : "\(day.reviews) reviews")
        let detail: Text? = switch (picked, day.cardsLeft) {
        // Today is still going: the queue, not this count, says what is left.
        case (0, _), (_, nil): nil
        case (_, 0?): Text("all done")
        case (_, let left?): Text("\(left) left")
        }
        return detail.map { Text("\(date): \(reviews) · \($0)") } ?? Text("\(date): \(reviews)")
    }

    /// The fill runs from red (little of the day done) through orange to green (done).
    private var legend: some View {
        HStack(spacing: 4) {
            Text("Behind")
            LinearGradient(
                colors: stride(from: 0, through: 1, by: 0.25).map { ReviewHeatmap.progress($0).color },
                startPoint: .leading,
                endPoint: .trailing
            )
            .frame(width: 36, height: 8)
            .clipShape(RoundedRectangle(cornerRadius: 2))
            Text("Done")
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("Colour runs from red, behind, through orange to green, done")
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
