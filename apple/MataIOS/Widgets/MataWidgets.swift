import MataUI
import SwiftUI
import WidgetKit

@main
struct MataWidgets: WidgetBundle {
    var body: some Widget {
        ReviewHeatmapWidget()
    }
}

/// Cards due today over a GitHub-style grid of the days you reviewed, from the snapshot
/// the app writes to the shared App Group container.
struct ReviewHeatmapWidget: Widget {
    var body: some WidgetConfiguration {
        // The kind stays "ReviewHeatmap": renaming it would drop widgets already placed.
        StaticConfiguration(kind: "ReviewHeatmap", provider: SnapshotProvider()) { entry in
            StudyWidgetView(entry: entry)
                .containerBackground(.background, for: .widget)
        }
        .configurationDisplayName("Study")
        .description("Cards due today and the days you reviewed.")
        .supportedFamilies([.systemSmall, .systemMedium])
    }
}

struct SnapshotEntry: TimelineEntry {
    var date: Date
    var content: Content

    enum Content {
        case snapshot(WidgetSnapshot)
        /// The app has not written a snapshot yet (never opened since install).
        case empty
        case failed(String)
    }
}

struct SnapshotProvider: TimelineProvider {
    func placeholder(in context: Context) -> SnapshotEntry {
        SnapshotEntry.sample(at: .now)
    }

    func getSnapshot(in context: Context, completion: @escaping (SnapshotEntry) -> Void) {
        let entry = load(at: .now)
        switch entry.content {
        case .snapshot:
            completion(entry)
        case .empty, .failed:
            // The gallery shows what the widget looks like, even before any reviews.
            completion(context.isPreview ? placeholder(in: context) : entry)
        }
    }

    /// The app reloads the timeline whenever reviews or due cards change; on its own the
    /// widget only needs to move on when the next study day starts.
    func getTimeline(in context: Context, completion: @escaping (Timeline<SnapshotEntry>) -> Void) {
        let now = Date.now
        let entry = load(at: now)
        guard case .snapshot(let snapshot) = entry.content else {
            completion(Timeline(entries: [entry], policy: .never))
            return
        }
        do {
            let rollover = try snapshot.activity.asOf(now, in: .current).nextDayStart(in: .current)
            completion(Timeline(entries: [entry, load(at: rollover)], policy: .atEnd))
        } catch {
            completion(Timeline(entries: [SnapshotEntry(date: now, content: .failed(error.localizedDescription))], policy: .never))
        }
    }

    private func load(at date: Date) -> SnapshotEntry {
        guard let store = WidgetSnapshotStore.shared else {
            return SnapshotEntry(date: date, content: .failed("No shared container"))
        }
        do {
            guard let snapshot = try store.load() else { return SnapshotEntry(date: date, content: .empty) }
            return SnapshotEntry(date: date, content: .snapshot(snapshot))
        } catch {
            return SnapshotEntry(date: date, content: .failed(error.localizedDescription))
        }
    }
}

struct StudyWidgetView: View {
    var entry: SnapshotEntry

    @Environment(\.calendar) private var calendar
    @Environment(\.widgetFamily) private var family

    var body: some View {
        switch entry.content {
        case .snapshot(let snapshot):
            switch Result(catching: { try snapshot.asOf(entry.date, in: calendar) }) {
            case .success(let day): content(day)
            case .failure(let error): message(error.localizedDescription)
            }
        case .empty:
            message("Open Mata to see your reviews")
        case .failed(let reason):
            message(reason)
        }
    }

    private func content(_ day: WidgetDay) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            ReviewHeatmap(activity: day.activity)
            HStack(alignment: .firstTextBaseline, spacing: 4) {
                due(day.due)
                Spacer(minLength: 4)
                Text("\(day.activity.currentStreak)d streak")
                    .foregroundStyle(.secondary)
            }
            .font(.caption2.weight(.medium))
            .monospacedDigit()
            .lineLimit(1)
            .minimumScaleFactor(0.8)
        }
    }

    @ViewBuilder
    private func due(_ counts: StudyCounts?) -> some View {
        switch counts {
        case .some(let counts) where counts.total > 0:
            Text("\(counts.total) due")
                .widgetAccentable()
            if family != .systemSmall {
                StudyCountsView(counts)
                    .padding(.leading, 4)
            }
        case .some:
            Label("Done", systemImage: "checkmark.circle.fill")
                .widgetAccentable()
        case .none:
            // Two study days on, reviews have come due that only the app can count.
            Text("Open Mata")
                .foregroundStyle(.secondary)
        }
    }

    private func message(_ text: String) -> some View {
        Text(text)
            .font(.caption)
            .foregroundStyle(.secondary)
            .multilineTextAlignment(.center)
    }
}

extension WidgetSnapshot {
    /// A plausible-looking year for the widget gallery, before the app has written data.
    static func sample(endingAt now: Date) throws -> WidgetSnapshot {
        let days = 53 * 7
        let counts = (0..<days).map { day in
            day % 9 == 4 || day % 13 == 7 ? 0 : day % 17 == 3 ? 1 : (day * 37 + day / 7 * 11) % 60
        }
        let left = (0..<days).map { day -> Int? in day % 5 == 1 || day % 17 == 3 ? (day * 13) % 60 + 1 : 0 }
        return WidgetSnapshot(
            activity: try ReviewActivity(
                todayStart: now, rolloverHour: 4, dailyReviews: counts, dailyCardsLeft: left, streakBeforeToday: 0
            ),
            due: StudyCounts(newCount: 10, learnCount: 3, reviewCount: 29),
            dueNextDay: StudyCounts(newCount: 20, learnCount: 0, reviewCount: 41)
        )
    }
}

extension SnapshotEntry {
    static func sample(at date: Date) -> SnapshotEntry {
        do {
            return SnapshotEntry(date: date, content: .snapshot(try .sample(endingAt: date)))
        } catch {
            return SnapshotEntry(date: date, content: .failed(error.localizedDescription))
        }
    }
}

#Preview(as: .systemSmall) {
    ReviewHeatmapWidget()
} timeline: {
    SnapshotEntry.sample(at: .now)
}

#Preview(as: .systemMedium) {
    ReviewHeatmapWidget()
} timeline: {
    SnapshotEntry.sample(at: .now)
}
