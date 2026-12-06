import SwiftUI
#if os(iOS)
import UIKit
#endif

/// Loading a review heatmap for a screen.
public enum ReviewActivityLoad: Sendable, Equatable {
    case loading
    case loaded(ReviewActivity)
    case failed(String)
}

/// The review heatmap with today's answers, the streak, and what its colours mean, for a
/// deck or the whole collection. Hovering or tapping a day shows its numbers instead;
/// the screen owns the pick so a tap anywhere else on it can clear it
/// (`clearsHeatmapPick`).
public struct ReviewActivityView: View {
    public var load: ReviewActivityLoad
    public var height: CGFloat
    @Binding public var picked: Int?

    @Environment(\.calendar) private var calendar

    public init(load: ReviewActivityLoad, picked: Binding<Int?>, height: CGFloat = 112) {
        self.load = load
        self._picked = picked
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
                    .accessibilityIdentifier("activity.heatmap")
                    .background {
                        GeometryReader { proxy in
                            Color.clear.preference(key: HeatmapFrameKey.self, value: proxy.frame(in: .global))
                        }
                    }
                HStack(alignment: .firstTextBaseline) {
                    caption(activity)
                        .monospacedDigit()
                        .accessibilityIdentifier("activity.caption")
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
            let today = Text("\(activity.today) today")
            let streak = Text("\(activity.currentStreak)-day streak")
            return Self.studyTime(reviews: activity.today, ms: activity.todayAnswerMs)
                .map { Text("\(today) · \($0) · \(streak)") } ?? Text("\(today) · \(streak)")
        }
        let date = Text(day.start, format: .dateTime.day().month(.abbreviated).year())
        var reviews = Text(day.reviews == 1 ? "1 review" : "\(day.reviews) reviews")
        if let time = Self.studyTime(reviews: day.reviews, ms: day.answerMs) {
            reviews = Text("\(reviews) · \(time)")
        }
        let detail: Text? = switch (picked, day.cardsLeft) {
        // Today is still going: the queue, not this count, says what is left.
        case (0, _), (_, nil): nil
        case (_, 0?): Text("all done")
        case (_, let left?): Text("\(left) left")
        }
        return detail.map { Text("\(date): \(reviews) · \($0)") } ?? Text("\(date): \(reviews)")
    }

    /// A day without answers took no time worth saying; an unknown time says nothing.
    private static func studyTime(reviews: Int, ms: Int?) -> Text? {
        guard reviews > 0, let ms else { return nil }
        return Text(verbatim: StudyTimeLabel.format(ms: ms))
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

struct HeatmapFrameKey: PreferenceKey {
    static let defaultValue: CGRect? = nil
    static func reduce(value: inout CGRect?, nextValue: () -> CGRect?) {
        value = nextValue() ?? value
    }
}

private struct ClearsHeatmapPick: ViewModifier {
    @Binding var picked: Int?
    @State private var heatmap: CGRect?

    func body(content: Content) -> some View {
        #if os(iOS)
        content
            .onPreferenceChange(HeatmapFrameKey.self) { heatmap = $0 }
            .background {
                WindowTapObserver { location in
                    if heatmap?.contains(location) != true { picked = nil }
                }
            }
        #else
        // A pointer's pick ends when it leaves the heatmap; nothing outlives it to clear.
        content
        #endif
    }
}

#if os(iOS)
/// Sees every tap in the window without taking it: a SwiftUI tap gesture on a list
/// claims the taps its rows' navigation links need.
private struct WindowTapObserver: UIViewRepresentable {
    var onTap: (CGPoint) -> Void

    func makeUIView(context: Context) -> ObserverView {
        let view = ObserverView()
        view.isUserInteractionEnabled = false
        view.onTap = onTap
        return view
    }

    func updateUIView(_ view: ObserverView, context: Context) {
        view.onTap = onTap
    }

    final class ObserverView: UIView, UIGestureRecognizerDelegate {
        var onTap: ((CGPoint) -> Void)?
        private var recognizer: UITapGestureRecognizer?

        override func didMoveToWindow() {
            super.didMoveToWindow()
            if let recognizer {
                recognizer.view?.removeGestureRecognizer(recognizer)
                self.recognizer = nil
            }
            guard let window else { return }
            let recognizer = UITapGestureRecognizer(target: self, action: #selector(tapped))
            recognizer.cancelsTouchesInView = false
            recognizer.delaysTouchesBegan = false
            recognizer.delaysTouchesEnded = false
            recognizer.delegate = self
            window.addGestureRecognizer(recognizer)
            self.recognizer = recognizer
        }

        @objc private func tapped(_ recognizer: UITapGestureRecognizer) {
            // Window coordinates are SwiftUI's global space.
            onTap?(recognizer.location(in: recognizer.view))
        }

        func gestureRecognizer(
            _ gestureRecognizer: UIGestureRecognizer,
            shouldRecognizeSimultaneouslyWith other: UIGestureRecognizer
        ) -> Bool { true }
    }
}
#endif

extension View {
    /// Clears a `ReviewActivityView`'s picked day on a tap anywhere in the window outside
    /// the heatmap, without taking the tap from what it lands on.
    public func clearsHeatmapPick(_ picked: Binding<Int?>) -> some View {
        modifier(ClearsHeatmapPick(picked: picked))
    }
}

#Preview {
    let counts = (0..<(53 * 7)).map { day in day % 9 == 4 ? 0 : day % 17 == 3 ? 1 : (day * 37) % 60 }
    let left = (0..<(53 * 7)).map { day -> Int? in day % 5 == 1 || day % 17 == 3 ? (day * 13) % 60 + 1 : 0 }
    let activity = try? ReviewActivity(
        todayStart: .now, rolloverHour: 4, dailyReviews: counts, dailyCardsLeft: left,
        dailyAnswerMs: counts.map { $0 * 7_300 }, streakBeforeToday: 12
    )
    return List {
        Section("Activity") {
            ReviewActivityView(load: activity.map(ReviewActivityLoad.loaded) ?? .loading, picked: .constant(nil))
        }
    }
}
