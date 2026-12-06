import Charts
import SwiftUI

/// Statistics for the collection or one deck: a study day's queue against the answers
/// that worked it down, and the review heatmap.
public struct StatsView: View {
    public typealias LoadActivity = @Sendable (StudyScope) async throws -> ReviewActivity
    /// The study day `daysAgo` days before today.
    public typealias LoadDay = @Sendable (StudyScope, _ daysAgo: Int) async throws -> StudyDay

    private let decks: [DeckSummary]
    private let loadActivity: LoadActivity
    private let loadDay: LoadDay
    private let describe: @MainActor (Error) -> String
    @Binding private var scope: StudyScope
    @State private var daysAgo = 0
    @State private var activity: ReviewActivityLoad = .loading
    @State private var day: DayLoad = .loading
    @State private var picked: Int?
    @AppStorage("stats.showsNew") private var showsNew = false
    @Environment(\.mataTheme) private var theme

    /// A year of weeks, as much as the heatmap fits on any screen.
    public static let activityDays: UInt32 = 53 * 7
    /// Anki's default learn-ahead limit: a longer pause lets learning cards come due on
    /// their own, so the queue line breaks there instead of sloping through it.
    public static let breakAfter: TimeInterval = 20 * 60

    enum DayLoad: Equatable {
        case loading
        case loaded(StudyDay)
        case failed(String)
    }

    public init(
        decks: [DeckSummary],
        scope: Binding<StudyScope>,
        loadActivity: @escaping LoadActivity,
        loadDay: @escaping LoadDay,
        describe: @escaping @MainActor (Error) -> String = { $0.localizedDescription }
    ) {
        self.decks = decks.sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
        self._scope = scope
        self.loadActivity = loadActivity
        self.loadDay = loadDay
        self.describe = describe
    }

    public var body: some View {
        Form {
            Section {
                Picker("Deck", selection: $scope) {
                    Text("Collection").tag(StudyScope.collection)
                    ForEach(decks) { deck in
                        Text(deck.name.replacingOccurrences(of: "::", with: " › ")).tag(StudyScope.deck(deck.id))
                    }
                }
                .accessibilityIdentifier("stats.deck")
            }
            Section {
                dayChart
            } header: {
                dayHeader
            }
            Section("Activity") {
                ReviewActivityView(load: activity, picked: $picked)
                    .accessibilityIdentifier("stats.activity")
            }
        }
        .formStyle(.grouped)
        .clearsHeatmapPick($picked)
        .task(id: scope) { await reloadActivity() }
        .task(id: DayKey(scope: scope, daysAgo: daysAgo)) { await reloadDay() }
    }

    private struct DayKey: Hashable {
        var scope: StudyScope
        var daysAgo: Int
    }

    private func reloadActivity() async {
        activity = .loading
        do {
            activity = .loaded(try await loadActivity(scope))
        } catch {
            activity = .failed(describe(error))
        }
    }

    private func reloadDay() async {
        day = .loading
        do {
            day = .loaded(try await loadDay(scope, daysAgo))
        } catch {
            day = .failed(describe(error))
        }
    }

    private var dayHeader: some View {
        HStack {
            Button("Previous Day", systemImage: "chevron.left") { daysAgo += 1 }
                .labelStyle(.iconOnly)
                .accessibilityIdentifier("stats.previousDay")
            Spacer()
            Text(dayTitle)
                .accessibilityIdentifier("stats.day")
            Spacer()
            Button("Next Day", systemImage: "chevron.right") { daysAgo -= 1 }
                .labelStyle(.iconOnly)
                .disabled(daysAgo == 0)
                .accessibilityIdentifier("stats.nextDay")
        }
        .buttonStyle(.borderless)
    }

    private var dayTitle: String {
        switch daysAgo {
        case 0: String(localized: "Today")
        case 1: String(localized: "Yesterday")
        default:
            if case .loaded(let day) = day {
                day.start.formatted(.dateTime.weekday(.wide).month().day())
            } else {
                String(localized: "\(daysAgo) days ago")
            }
        }
    }

    @ViewBuilder
    private var dayChart: some View {
        switch day {
        case .loading:
            ProgressView().frame(maxWidth: .infinity, minHeight: 220)
        case .failed(let message):
            Text("Couldn’t load answers: \(message)")
                .font(.caption)
                .foregroundStyle(.secondary)
        case .loaded(let day):
            let chart = StudyDayChart(day, breakAfter: Self.breakAfter)
            if chart.isEmpty {
                Text("No answers on this day")
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, minHeight: 120)
                    .accessibilityIdentifier("stats.noAnswers")
            } else {
                VStack(alignment: .leading, spacing: Spacing.s) {
                    StudyDayChartView(chart: chart, showsNew: showsNew, palette: theme.palette)
                        .frame(height: 220)
                        .accessibilityIdentifier("stats.chart")
                    Toggle("Show new cards", isOn: $showsNew)
                        .font(.caption)
                        .accessibilityIdentifier("stats.showsNew")
                    if chart.unrecorded > 0 {
                        Text("\(chart.unrecorded) answers have no queue size: answered in Anki or an older Mata, or while Mata was still loading its model.")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
            }
        }
    }
}

/// The queue left (left axis) against the running count of Good and Easy answers (right
/// axis, scaled onto the left one so both share the plot), with Again as dots.
struct StudyDayChartView: View {
    let chart: StudyDayChart
    let showsNew: Bool
    let palette: Palette

    var body: some View {
        let queueTicks = StudyDayChart.ticks(upTo: max(1, chart.queueMax(includingNew: showsNew)), about: 4)
        let passedTicks = StudyDayChart.ticks(upTo: max(1, chart.passes), about: 4)
        // Both axes end on their last tick, so the right one's top lines up with the left's.
        let scale = Double(queueTicks.last ?? 1) / Double(passedTicks.last ?? 1)
        Chart {
            ForEach(chart.queue) { point in
                LineMark(
                    x: .value("Time", point.date),
                    y: .value("Due", point.due),
                    series: .value("Line", "due \(point.segment)")
                )
                .interpolationMethod(.stepEnd)
                .foregroundStyle(by: .value("Series", "Due"))
            }
            ForEach(chart.isolatedQueue) { point in
                PointMark(x: .value("Time", point.date), y: .value("Due", point.due))
                    .symbolSize(16)
                    .foregroundStyle(by: .value("Series", "Due"))
            }
            if showsNew {
                ForEach(chart.queue) { point in
                    LineMark(
                        x: .value("Time", point.date),
                        y: .value("New", point.new),
                        series: .value("Line", "new \(point.segment)")
                    )
                    .interpolationMethod(.stepEnd)
                    .foregroundStyle(by: .value("Series", "New"))
                }
            }
            ForEach(chart.passed) { mark in
                LineMark(
                    x: .value("Time", mark.date),
                    y: .value("Good", Double(mark.value) * scale),
                    series: .value("Line", "good")
                )
                .interpolationMethod(.stepEnd)
                .foregroundStyle(by: .value("Series", "Good"))
            }
            ForEach(chart.again) { mark in
                PointMark(x: .value("Time", mark.date), y: .value("Due", mark.value))
                    .symbolSize(24)
                    .foregroundStyle(by: .value("Series", "Again"))
            }
        }
        .chartForegroundStyleScale([
            "Due": palette.accent,
            "New": Color.blue,
            "Good": Color.green,
            "Again": palette.again,
        ])
        .chartYScale(domain: 0...Double(queueTicks.last ?? 1))
        .chartYAxis {
            AxisMarks(position: .leading, values: queueTicks.map(Double.init))
            AxisMarks(position: .trailing, values: passedTicks.map { Double($0) * scale }) { value in
                AxisValueLabel {
                    if let scaled = value.as(Double.self) {
                        Text(verbatim: String(Int((scaled / scale).rounded())))
                            .foregroundStyle(Color.green)
                    }
                }
            }
        }
        .chartXAxis {
            AxisMarks(values: .automatic(desiredCount: 5)) { _ in
                AxisGridLine()
                AxisValueLabel(format: .dateTime.hour().minute())
            }
        }
        .chartLegend(position: .bottom)
    }
}
