import Foundation

/// One answer on a study day and the scope's queue right after it.
public struct StudyStep: Sendable, Hashable {
    public var answeredAt: Date
    public var rating: Rating
    /// Whether the card lives in the scope. Answers elsewhere still move the scope's queue
    /// (the model's state is shared), so they step its line without counting as its answers.
    public var inScope: Bool
    /// `nil` when no Mata device recorded the queue: answers from Anki or older builds.
    public var left: StudyCounts?

    public init(answeredAt: Date, rating: Rating, inScope: Bool, left: StudyCounts?) {
        self.answeredAt = answeredAt
        self.rating = rating
        self.inScope = inScope
        self.left = left
    }
}

/// Every answer that concerns a scope on one study day, oldest first.
public struct StudyDay: Sendable, Hashable {
    public var start: Date
    public var end: Date
    public var steps: [StudyStep]

    public init(start: Date, end: Date, steps: [StudyStep]) {
        self.start = start
        self.end = end
        self.steps = steps
    }
}

/// What the study-day chart draws: the queue left after each recorded answer, the running
/// count of passing answers, and where Again was pressed.
public struct StudyDayChart: Sendable, Equatable {
    public struct QueuePoint: Sendable, Hashable, Identifiable {
        public var id: Int
        public var date: Date
        /// Reviews and learning steps still due today.
        public var due: Int
        public var new: Int
        /// Consecutive points share a segment; a break starts a new one, so the line does
        /// not draw a slope through time nobody studied.
        public var segment: Int
    }

    public struct Mark: Sendable, Hashable, Identifiable {
        public var id: Int
        public var date: Date
        public var value: Int
    }

    public var queue: [QueuePoint]
    /// The running total of Good and Easy answers in the scope, at each one, starting from
    /// 0 at the day's first answer and held to its last so even one pass draws a step.
    public var passed: [Mark]
    /// Each Again in the scope, at the due count it left (the last recorded one when the
    /// answer itself went unrecorded).
    public var again: [Mark]
    /// Answers in the scope whose queue no Mata device recorded.
    public var unrecorded: Int

    /// `breakAfter` is the longest pause the queue line still joins across: past it, the
    /// queue drifted on its own (learning cards came due) rather than through answers.
    public init(_ day: StudyDay, breakAfter: TimeInterval) {
        var queue: [QueuePoint] = []
        var passed: [Mark] = []
        var again: [Mark] = []
        var unrecorded = 0
        var passes = 0
        var segment = 0
        var lastDue: Int?
        for (index, step) in day.steps.enumerated() {
            if let left = step.left {
                if let previous = queue.last, step.answeredAt.timeIntervalSince(previous.date) > breakAfter {
                    segment += 1
                }
                let due = left.reviewCount + left.learnCount
                queue.append(QueuePoint(id: index, date: step.answeredAt, due: due, new: left.newCount, segment: segment))
                lastDue = due
            }
            guard step.inScope else { continue }
            if step.left == nil { unrecorded += 1 }
            switch step.rating {
            case .good, .easy:
                passes += 1
                passed.append(Mark(id: index, date: step.answeredAt, value: passes))
            case .again:
                if let lastDue { again.append(Mark(id: index, date: step.answeredAt, value: lastDue)) }
            case .hard:
                break
            }
        }
        if let first = day.steps.first, let last = day.steps.last, passes > 0 {
            if passed.first?.date != first.answeredAt {
                passed.insert(Mark(id: -1, date: first.answeredAt, value: 0), at: 0)
            }
            if passed.last?.date != last.answeredAt {
                passed.append(Mark(id: day.steps.count, date: last.answeredAt, value: passes))
            }
        }
        self.queue = queue
        self.passed = passed
        self.again = again
        self.unrecorded = unrecorded
    }

    public var isEmpty: Bool { queue.isEmpty && passed.isEmpty && again.isEmpty }

    /// The total of Good and Easy answers by the end of the day.
    public var passes: Int { passed.last?.value ?? 0 }

    /// Queue points alone in their segment, which a line cannot draw.
    public var isolatedQueue: [QueuePoint] {
        Dictionary(grouping: queue, by: \.segment).values.filter { $0.count == 1 }.flatMap { $0 }.sorted { $0.id < $1.id }
    }

    /// The largest value the queue line reaches, with or without new cards.
    public func queueMax(includingNew: Bool) -> Int {
        queue.map { includingNew ? max($0.due, $0.new) : $0.due }.max() ?? 0
    }

    /// Round axis values from 0 through at least `max`: `about` steps of 1, 2 or 5 times
    /// a power of ten.
    public static func ticks(upTo max: Int, about count: Int) -> [Int] {
        guard max > 0, count > 0 else { return [0] }
        let rough = Double(max) / Double(count)
        let magnitude = pow(10, floor(log10(rough)))
        let step = Swift.max(1, Int([1.0, 2, 5, 10].map { $0 * magnitude }.first { $0 >= rough } ?? rough))
        let last = (max + step - 1) / step * step
        return Array(stride(from: 0, through: last, by: step))
    }
}
