import SwiftUI

/// GitHub-style contribution grid of answers per study day: one column per week (the
/// current week rightmost), one row per weekday starting at the calendar's first weekday.
/// A past day that left cards gets a border: red after a single answer, orange otherwise.
/// Fits as many whole weeks of square cells as the proposed size allows.
public struct ReviewHeatmap: View {
    public var activity: ReviewActivity
    public var cellSpacing: CGFloat

    @Environment(\.calendar) private var calendar

    public init(activity: ReviewActivity, cellSpacing: CGFloat = 3) {
        self.activity = activity
        self.cellSpacing = cellSpacing
    }

    public var body: some View {
        Canvas { context, size in
            let spacing = cellSpacing
            let cell = (size.height - spacing * CGFloat(HeatmapLayout.rows - 1)) / CGFloat(HeatmapLayout.rows)
            guard cell > 0 else { return }
            let layout = HeatmapLayout(
                weeks: max(1, Int((size.width + spacing) / (cell + spacing))),
                todayRow: HeatmapLayout.row(of: activity.todayStart, in: calendar)
            )
            let counts = activity.dailyReviews
            let visible = counts.suffix(layout.visibleDays)
            let levels = HeatmapLevels(counts: visible)
            let gridWidth = CGFloat(layout.weeks) * (cell + spacing) - spacing
            let originX = (size.width - gridWidth) / 2
            for column in 0..<layout.weeks {
                for row in 0..<HeatmapLayout.rows {
                    guard let ago = layout.daysAgo(column: column, row: row) else { continue }
                    let count = ago < counts.count ? counts[counts.count - 1 - ago] : 0
                    let rect = CGRect(
                        x: originX + CGFloat(column) * (cell + spacing),
                        y: CGFloat(row) * (cell + spacing),
                        width: cell,
                        height: cell
                    )
                    context.fill(
                        Path(roundedRect: rect, cornerRadius: cell * 0.22),
                        with: .color(Self.color(level: levels.level(count)))
                    )
                    if let mark = activity.mark(daysAgo: ago) {
                        // Inside the cell, so marks never bleed into the spacing.
                        let width = max(1, cell * 0.14)
                        let inset = rect.insetBy(dx: width / 2, dy: width / 2)
                        context.stroke(
                            Path(roundedRect: inset, cornerRadius: max(0, cell * 0.22 - width / 2)),
                            with: .color(Self.color(mark: mark)),
                            lineWidth: width
                        )
                    }
                }
            }
        }
        .accessibilityElement()
        .accessibilityLabel(Text("Reviews: \(activity.today) today, \(activity.currentStreak)-day streak"))
    }

    /// One green at rising opacity, so the system's tinted and monochrome widget modes
    /// keep the intensity ramp.
    private static func color(level: Int) -> Color {
        let opacity: [Double] = [0, 0.3, 0.5, 0.75, 1]
        return level == 0 ? Color.primary.opacity(0.08) : green.opacity(opacity[level])
    }

    private static let green = Color(red: 0.16, green: 0.73, blue: 0.33)

    private static func color(mark: DayMark) -> Color {
        switch mark {
        case .oneCard: .red
        case .unfinished: .orange
        }
    }
}

/// Grid geometry: which day each cell shows.
struct HeatmapLayout: Equatable {
    static let rows = 7
    var weeks: Int
    /// Today's row, counted from the calendar's first weekday.
    var todayRow: Int

    /// Every day from the top of the oldest column through today.
    var visibleDays: Int { (weeks - 1) * Self.rows + todayRow + 1 }

    /// How many days before today the cell shows; `nil` for the rest of this week.
    func daysAgo(column: Int, row: Int) -> Int? {
        let ago = (weeks - 1 - column) * Self.rows + todayRow - row
        return ago >= 0 ? ago : nil
    }

    static func row(of day: Date, in calendar: Calendar) -> Int {
        (calendar.component(.weekday, from: day) - calendar.firstWeekday + rows) % rows
    }
}

/// GitHub's intensity scale: no answers, then quartiles of the shown days that have any,
/// so a heavy review day never washes the rest of the grid out.
struct HeatmapLevels: Equatable {
    private var bounds: [Int]

    init(counts: some Sequence<Int>) {
        let studied = counts.filter { $0 > 0 }.sorted()
        bounds = studied.isEmpty ? [] : (1...3).map { studied[(studied.count - 1) * $0 / 4] }
    }

    /// 0 for no answers, otherwise 1...4.
    func level(_ count: Int) -> Int {
        guard count > 0 else { return 0 }
        return 1 + bounds.prefix { count > $0 }.count
    }
}
