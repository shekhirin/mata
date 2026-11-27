import MataUI
import SwiftUI
import WidgetKit

@main
struct MataWidgets: WidgetBundle {
    var body: some Widget {
        ReviewHeatmapWidget()
    }
}

/// GitHub-style grid of the days you reviewed, from the snapshot the app writes to the
/// shared App Group container.
struct ReviewHeatmapWidget: Widget {
    var body: some WidgetConfiguration {
        StaticConfiguration(kind: "ReviewHeatmap", provider: ActivityProvider()) { entry in
            HeatmapWidgetView(entry: entry)
                .containerBackground(.background, for: .widget)
        }
        .configurationDisplayName("Review Heatmap")
        .description("The days you reviewed, GitHub style.")
        .supportedFamilies([.systemSmall, .systemMedium])
    }
}

struct ActivityEntry: TimelineEntry {
    var date: Date
    var content: Content

    enum Content {
        case activity(ReviewActivity)
        /// The app has not written a snapshot yet (never opened since install).
        case empty
        case failed(String)
    }
}

struct ActivityProvider: TimelineProvider {
    func placeholder(in context: Context) -> ActivityEntry {
        ActivityEntry(date: .now, content: .activity(.sample(endingAt: .now)))
    }

    func getSnapshot(in context: Context, completion: @escaping (ActivityEntry) -> Void) {
        let entry = load(at: .now)
        switch entry.content {
        case .activity:
            completion(entry)
        case .empty, .failed:
            // The gallery shows what the widget looks like, even before any reviews.
            completion(context.isPreview ? placeholder(in: context) : entry)
        }
    }

    /// The app reloads the timeline whenever reviews change; on its own the grid only
    /// needs to move on when the next study day starts.
    func getTimeline(in context: Context, completion: @escaping (Timeline<ActivityEntry>) -> Void) {
        let now = Date.now
        let entry = load(at: now)
        guard case .activity(let activity) = entry.content else {
            completion(Timeline(entries: [entry], policy: .never))
            return
        }
        do {
            let rollover = try activity.asOf(now, in: .current).nextDayStart(in: .current)
            completion(Timeline(entries: [entry, load(at: rollover)], policy: .atEnd))
        } catch {
            completion(Timeline(entries: [ActivityEntry(date: now, content: .failed(error.localizedDescription))], policy: .never))
        }
    }

    private func load(at date: Date) -> ActivityEntry {
        guard let store = ReviewActivityStore.shared else {
            return ActivityEntry(date: date, content: .failed("No shared container"))
        }
        do {
            guard let activity = try store.load() else { return ActivityEntry(date: date, content: .empty) }
            return ActivityEntry(date: date, content: .activity(activity))
        } catch {
            return ActivityEntry(date: date, content: .failed(error.localizedDescription))
        }
    }
}

struct HeatmapWidgetView: View {
    var entry: ActivityEntry

    @Environment(\.calendar) private var calendar

    var body: some View {
        switch entry.content {
        case .activity(let snapshot):
            switch Result(catching: { try snapshot.asOf(entry.date, in: calendar) }) {
            case .success(let activity): heatmap(activity)
            case .failure(let error): message(error.localizedDescription)
            }
        case .empty:
            message("Open Mata to see your reviews")
        case .failed(let reason):
            message(reason)
        }
    }

    private func heatmap(_ activity: ReviewActivity) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            ReviewHeatmap(activity: activity)
            HStack(alignment: .firstTextBaseline) {
                Text("\(activity.today) today")
                Spacer(minLength: 4)
                Text("\(activity.currentStreak)d streak")
            }
            .font(.caption2.weight(.medium))
            .foregroundStyle(.secondary)
            .monospacedDigit()
            .lineLimit(1)
        }
    }

    private func message(_ text: String) -> some View {
        Text(text)
            .font(.caption)
            .foregroundStyle(.secondary)
            .multilineTextAlignment(.center)
    }
}

extension ReviewActivity {
    /// A plausible-looking year for the widget gallery, before the app has written data.
    static func sample(endingAt now: Date) -> ReviewActivity {
        let days = 53 * 7
        let counts = (0..<days).map { day in
            day % 9 == 4 || day % 13 == 7 ? 0 : (day * 37 + day / 7 * 11) % 60
        }
        return ReviewActivity(todayStart: now, rolloverHour: 4, dailyReviews: counts, streakBeforeToday: 0)
    }
}

#Preview(as: .systemSmall) {
    ReviewHeatmapWidget()
} timeline: {
    ActivityEntry(date: .now, content: .activity(.sample(endingAt: .now)))
}

#Preview(as: .systemMedium) {
    ReviewHeatmapWidget()
} timeline: {
    ActivityEntry(date: .now, content: .activity(.sample(endingAt: .now)))
}
