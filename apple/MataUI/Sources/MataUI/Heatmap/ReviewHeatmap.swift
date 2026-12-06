import SwiftUI

/// GitHub-style contribution grid of answers per study day: one column per week (the
/// current week rightmost), one row per weekday starting at the calendar's first weekday.
/// A day that left cards (today: so far) is painted by how far it got: red after a single answer,
/// otherwise from red (little done) through orange to green (nearly done).
/// Fits as many whole weeks of square cells as the proposed size allows.
public struct ReviewHeatmap: View {
    public var activity: ReviewActivity
    public var cellSpacing: CGFloat
    /// The day picked by hovering or tapping, as days before today; `nil` leaves the
    /// grid inert (widgets take no input).
    public var selection: Binding<Int?>?

    @Environment(\.calendar) private var calendar

    public init(activity: ReviewActivity, cellSpacing: CGFloat = 3, selection: Binding<Int?>? = nil) {
        self.activity = activity
        self.cellSpacing = cellSpacing
        self.selection = selection
    }

    public var body: some View {
        GeometryReader { proxy in
            let todayRow = HeatmapLayout.row(of: activity.todayStart, in: calendar)
            let geometry = HeatmapGeometry(size: proxy.size, spacing: cellSpacing, todayRow: todayRow)
            canvas(geometry)
                .modifier(PickDay(geometry: geometry, selection: selection))
        }
        .accessibilityElement()
        .accessibilityLabel(accessibilitySummary)
    }

    private var accessibilitySummary: Text {
        let streak = Text("\(activity.currentStreak)-day streak")
        guard activity.today > 0, let ms = activity.todayAnswerMs else {
            return Text("Reviews: \(activity.today) today, \(streak)")
        }
        let time = Text(verbatim: StudyTimeLabel.format(ms: ms))
        return Text("Reviews: \(activity.today) today in \(time), \(streak)")
    }

    private func canvas(_ geometry: HeatmapGeometry?) -> some View {
        let picked = selection?.wrappedValue
        return Canvas { context, _ in
            guard let geometry else { return }
            let layout = geometry.layout
            let counts = activity.dailyReviews
            let levels = HeatmapLevels(counts: counts.suffix(layout.visibleDays))
            let radius = geometry.cell * 0.22
            for column in 0..<layout.weeks {
                for row in 0..<HeatmapLayout.rows {
                    guard let ago = layout.daysAgo(column: column, row: row) else { continue }
                    let count = ago < counts.count ? counts[counts.count - 1 - ago] : 0
                    let rect = geometry.rect(column: column, row: row)
                    context.fill(
                        Path(roundedRect: rect, cornerRadius: radius),
                        with: .color(Self.color(level: levels.level(count), mark: activity.mark(daysAgo: ago)))
                    )
                    if ago == picked {
                        let width = geometry.outlineWidth
                        context.stroke(
                            Path(roundedRect: rect.insetBy(dx: -width / 2, dy: -width / 2), cornerRadius: radius + width / 2),
                            with: .color(.primary),
                            lineWidth: width
                        )
                    }
                }
            }
        }
    }

    /// One hue at rising opacity, so the system's tinted and monochrome widget modes keep
    /// the intensity ramp: green for finished (or unknown) days, red through orange to
    /// green with the share done, and solid red for a single answer.
    private static func color(level: Int, mark: DayMark?) -> Color {
        let opacity: [Double] = [0, 0.3, 0.5, 0.75, 1]
        guard level > 0 else { return Color.primary.opacity(0.08) }
        switch mark {
        case .oneCard?:
            return red.color
        case .unfinished(let completion)?:
            return progress(completion).color.opacity(opacity[level])
        case nil:
            return green.color.opacity(opacity[level])
        }
    }

    /// Red at nothing done, orange halfway, green at done.
    static func progress(_ completion: Double) -> HSB {
        completion < 0.5
            ? red.blended(toward: orange, by: completion * 2)
            : orange.blended(toward: green, by: (completion - 0.5) * 2)
    }

    private static let green = HSB(hue: 0.385, saturation: 0.78, brightness: 0.73)
    private static let orange = HSB(hue: 0.09, saturation: 1, brightness: 1)
    private static let red = HSB(hue: 0, saturation: 0.78, brightness: 0.93)
}

/// Blended by hue, which keeps every step vivid; blending sRGB channels muddies the
/// way from orange to green into olive. (SwiftUI's `Color.mix` needs iOS 18.)
struct HSB: Equatable {
    var hue: Double
    var saturation: Double
    var brightness: Double

    func blended(toward other: HSB, by fraction: Double) -> HSB {
        HSB(
            hue: hue + (other.hue - hue) * fraction,
            saturation: saturation + (other.saturation - saturation) * fraction,
            brightness: brightness + (other.brightness - brightness) * fraction
        )
    }

    var color: Color { Color(hue: hue, saturation: saturation, brightness: brightness) }
}

/// Hover (pointer), tap, and press-and-hold-then-slide (touch) pick a day. The hold
/// comes first so a quick swipe still scrolls the list the heatmap sits in; a tap off the
/// grid clears the pick, as does a tap outside the heatmap (`clearsHeatmapPick`).
private struct PickDay: ViewModifier {
    var geometry: HeatmapGeometry?
    var selection: Binding<Int?>?

    /// Long enough that a scroll starting on the grid is not taken for a scrub.
    private static let holdBeforeScrub = 0.25

    func body(content: Content) -> some View {
        if let selection, let geometry {
            content
                .contentShape(Rectangle())
                .onContinuousHover { phase in
                    switch phase {
                    case .active(let point): selection.wrappedValue = geometry.daysAgo(at: point)
                    case .ended: selection.wrappedValue = nil
                    }
                }
                .gesture(
                    LongPressGesture(minimumDuration: Self.holdBeforeScrub)
                        .sequenced(before: DragGesture(minimumDistance: 0))
                        .onChanged { value in
                            guard case .second(true, let drag?) = value,
                                  let day = geometry.daysAgo(at: drag.location) else { return }
                            selection.wrappedValue = day
                        }
                )
                .simultaneousGesture(SpatialTapGesture().onEnded { tap in
                    selection.wrappedValue = geometry.daysAgo(at: tap.location)
                })
                #if os(iOS)
                .sensoryFeedback(.selection, trigger: selection.wrappedValue) { _, new in new != nil }
                #endif
        } else {
            content
        }
    }
}

/// Where the cells sit in a given size: as many whole weeks of square cells as fit,
/// centred, inside a margin of one cell gap so the picked day's outline, which reaches
/// into the gaps around it, is never clipped at the grid's edge.
struct HeatmapGeometry: Equatable {
    var cell: CGFloat
    var spacing: CGFloat
    var originX: CGFloat
    var originY: CGFloat
    var layout: HeatmapLayout

    /// `nil` when the size has no room for a cell.
    init?(size: CGSize, spacing: CGFloat, todayRow: Int) {
        let rows = CGFloat(HeatmapLayout.rows)
        let cell = (size.height - spacing * (rows - 1) - 2 * spacing) / rows
        guard cell > 0 else { return nil }
        let weeks = max(1, Int((size.width - 2 * spacing + spacing) / (cell + spacing)))
        self.cell = cell
        self.spacing = spacing
        self.layout = HeatmapLayout(weeks: weeks, todayRow: todayRow)
        self.originX = (size.width - (CGFloat(weeks) * (cell + spacing) - spacing)) / 2
        self.originY = spacing
    }

    /// Outside the cell and within the gap, so neighbours stay unobscured.
    var outlineWidth: CGFloat { spacing * 0.7 }

    func rect(column: Int, row: Int) -> CGRect {
        CGRect(
            x: originX + CGFloat(column) * (cell + spacing),
            y: originY + CGFloat(row) * (cell + spacing),
            width: cell,
            height: cell
        )
    }

    /// The day under `point`; the gap after a cell belongs to it, so the pick never
    /// flickers off between cells.
    func daysAgo(at point: CGPoint) -> Int? {
        let pitch = cell + spacing
        let x = point.x - originX
        let y = point.y - originY
        guard x >= 0, y >= 0 else { return nil }
        let column = Int(x / pitch)
        let row = Int(y / pitch)
        guard column < layout.weeks, row < HeatmapLayout.rows else { return nil }
        return layout.daysAgo(column: column, row: row)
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
