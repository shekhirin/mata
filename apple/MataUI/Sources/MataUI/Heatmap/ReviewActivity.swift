import Foundation

/// Anki's study days: each starts at the collection's rollover hour on a local calendar
/// day, so across a DST change a study day lasts 23 or 25 hours.
public struct StudyCalendar: Sendable {
    public var calendar: Calendar
    public var rolloverHour: Int

    public init(calendar: Calendar, rolloverHour: Int) {
        self.calendar = calendar
        self.rolloverHour = rolloverHour
    }

    public enum Failure: Error, Equatable {
        /// The calendar has no rollover hour on the day of this date.
        case noDayStart(Date)
    }

    /// The start of the study day containing `date`.
    public func dayStart(containing date: Date) throws -> Date {
        let sameDay = try rollover(onDayOf: date)
        guard sameDay > date else { return sameDay }
        return try dayStart(sameDay, offsetBy: -1)
    }

    /// The start of the study day `days` after the one starting at `start`.
    public func dayStart(_ start: Date, offsetBy days: Int) throws -> Date {
        guard let day = calendar.date(byAdding: .day, value: days, to: start) else {
            throw Failure.noDayStart(start)
        }
        return try rollover(onDayOf: day)
    }

    /// Whole study days from the one starting at `from` to the one starting at `to`.
    public func days(from: Date, to: Date) -> Int {
        calendar.dateComponents([.day], from: from, to: to).day ?? 0
    }

    private func rollover(onDayOf date: Date) throws -> Date {
        // A rollover hour skipped by a DST change starts the day at the next valid time.
        guard let start = calendar.date(bySettingHour: rolloverHour, minute: 0, second: 0, of: date) else {
            throw Failure.noDayStart(date)
        }
        return start
    }
}

/// One study day of a heatmap.
public struct ReviewDay: Sendable, Equatable {
    public var start: Date
    public var reviews: Int
    /// Reviews and learning cards left at the end of the day; `nil` when nobody knows.
    public var cardsLeft: Int?
    /// Time spent answering, in milliseconds; `nil` when the snapshot predates it.
    public var answerMs: Int?

    public init(start: Date, reviews: Int, cardsLeft: Int?, answerMs: Int?) {
        self.start = start
        self.reviews = reviews
        self.cardsLeft = cardsLeft
        self.answerMs = answerMs
    }
}

/// How a study day that had answers fell short (today: so far); finished days have no
/// mark.
public enum DayMark: Sendable, Equatable {
    /// A single answer while cards were left: the streak kept, nothing more.
    case oneCard
    /// Answers, but cards were still left at the end of the day. `completion` is the
    /// share of the day's work done, answers over answers plus cards left, in (0, 1).
    case unfinished(completion: Double)
}

/// Answers per study day, oldest first, for a review heatmap; the last entry is the study
/// day that began at `todayStart` (the collection's rollover hour, not midnight).
public struct ReviewActivity: Codable, Sendable, Equatable {
    public var todayStart: Date
    public var rolloverHour: Int
    public var dailyReviews: [Int]
    /// Reviews and learning cards left at the end of each day of `dailyReviews`, aligned
    /// with it; `nil` where nobody knows (no Mata device studied a tracked day).
    public var dailyCardsLeft: [Int?]
    /// Milliseconds spent answering on each day of `dailyReviews` (Anki's `revlog.time`,
    /// capped per answer by its deck's options), aligned with it; `nil` where a widget
    /// snapshot written before study time existed doesn't know.
    public var dailyAnswerMs: [Int?]
    /// Consecutive studied days ending yesterday, over the whole history: the heatmap's
    /// window is only what fits on screen.
    public var streakBeforeToday: Int

    public enum Failure: Error, Equatable {
        case misalignedCardsLeft(reviews: Int, cardsLeft: Int)
        case misalignedAnswerTime(reviews: Int, answerTime: Int)
    }

    /// `dailyCardsLeft` or `dailyAnswerMs` `nil` leaves every day unknown.
    public init(
        todayStart: Date, rolloverHour: Int, dailyReviews: [Int], dailyCardsLeft: [Int?]? = nil,
        dailyAnswerMs: [Int?]? = nil, streakBeforeToday: Int
    ) throws {
        let cardsLeft = dailyCardsLeft ?? Array(repeating: nil, count: dailyReviews.count)
        guard cardsLeft.count == dailyReviews.count else {
            throw Failure.misalignedCardsLeft(reviews: dailyReviews.count, cardsLeft: cardsLeft.count)
        }
        let answerMs = dailyAnswerMs ?? Array(repeating: nil, count: dailyReviews.count)
        guard answerMs.count == dailyReviews.count else {
            throw Failure.misalignedAnswerTime(reviews: dailyReviews.count, answerTime: answerMs.count)
        }
        self.todayStart = todayStart
        self.rolloverHour = rolloverHour
        self.dailyReviews = dailyReviews
        self.dailyCardsLeft = cardsLeft
        self.dailyAnswerMs = answerMs
        self.streakBeforeToday = streakBeforeToday
    }

    private enum CodingKeys: String, CodingKey {
        case todayStart, rolloverHour, dailyReviews, dailyCardsLeft, dailyAnswerMs, streakBeforeToday
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        // Snapshots written before cards left or answer time existed lack them: every day
        // is unknown until the app rewrites the snapshot.
        try self.init(
            todayStart: c.decode(Date.self, forKey: .todayStart),
            rolloverHour: c.decode(Int.self, forKey: .rolloverHour),
            dailyReviews: c.decode([Int].self, forKey: .dailyReviews),
            dailyCardsLeft: c.decodeIfPresent([Int?].self, forKey: .dailyCardsLeft),
            dailyAnswerMs: c.decodeIfPresent([Int?].self, forKey: .dailyAnswerMs),
            streakBeforeToday: c.decode(Int.self, forKey: .streakBeforeToday)
        )
    }

    /// The mark of the day `daysAgo` before today. Today's count is what is left so far,
    /// so its mark follows the study through the day instead of reading as finished from
    /// the first answer. Days without answers or whose count is unknown stay unmarked: a
    /// missing count never reads as falling short.
    public func mark(daysAgo: Int) -> DayMark? {
        guard daysAgo >= 0, daysAgo < dailyReviews.count else { return nil }
        let index = dailyReviews.count - 1 - daysAgo
        let reviews = dailyReviews[index]
        guard reviews > 0, let left = dailyCardsLeft[index], left > 0 else { return nil }
        return reviews == 1 ? .oneCard : .unfinished(completion: Double(reviews) / Double(reviews + left))
    }

    /// What the heatmap knows about the day `daysAgo` before today; `nil` outside the
    /// history.
    public func day(daysAgo: Int, in calendar: Calendar) throws -> ReviewDay? {
        guard daysAgo >= 0, daysAgo < dailyReviews.count else { return nil }
        let index = dailyReviews.count - 1 - daysAgo
        let study = StudyCalendar(calendar: calendar, rolloverHour: rolloverHour)
        return ReviewDay(
            start: try study.dayStart(todayStart, offsetBy: -daysAgo),
            reviews: dailyReviews[index],
            cardsLeft: dailyCardsLeft[index],
            answerMs: dailyAnswerMs[index]
        )
    }

    public var today: Int { dailyReviews.last ?? 0 }

    /// Milliseconds spent answering today so far; `nil` when unknown.
    public var todayAnswerMs: Int? { dailyAnswerMs.last ?? 0 }

    /// Consecutive study days with answers up to today. A day without answers yet still
    /// counts as "today" for the streak (as the Review Heatmap add-on shows it), so the
    /// streak only breaks once a whole day passes unstudied.
    public var currentStreak: Int { streakBeforeToday + (today > 0 ? 1 : 0) }

    /// When the next study day starts, so a widget knows when today's cell goes stale.
    public func nextDayStart(in calendar: Calendar) throws -> Date {
        try study(calendar).dayStart(todayStart, offsetBy: 1)
    }

    /// The same history seen from `now`: study days that began since the snapshot was
    /// taken have no answers yet (the app records them when it next runs).
    public func asOf(_ now: Date, in calendar: Calendar) throws -> ReviewActivity {
        let study = study(calendar)
        let nowStart = try study.dayStart(containing: now)
        let elapsed = study.days(from: todayStart, to: nowStart)
        guard elapsed > 0 else { return self }
        let dropped = min(elapsed, dailyReviews.count)
        return try ReviewActivity(
            todayStart: nowStart,
            rolloverHour: rolloverHour,
            dailyReviews: dailyReviews.dropFirst(dropped) + Array(repeating: 0, count: dropped),
            dailyCardsLeft: dailyCardsLeft.dropFirst(dropped) + Array(repeating: nil, count: dropped),
            dailyAnswerMs: dailyAnswerMs.dropFirst(dropped) + Array(repeating: 0, count: dropped),
            // Only the snapshot's today can join the streak; every later day is unstudied.
            streakBeforeToday: elapsed == 1 && today > 0 ? currentStreak : 0
        )
    }

    private func study(_ calendar: Calendar) -> StudyCalendar {
        StudyCalendar(calendar: calendar, rolloverHour: rolloverHour)
    }
}

/// How long a day's answers took, for a caption: seconds under a minute, then whole
/// minutes, then hours and minutes.
public enum StudyTimeLabel {
    public static func format(ms: Int) -> String {
        let seconds = (ms + 500) / 1000
        if seconds < 60 { return "\(seconds) s" }
        let minutes = (seconds + 30) / 60
        if minutes < 60 { return "\(minutes) min" }
        let (hours, rest) = minutes.quotientAndRemainder(dividingBy: 60)
        return rest == 0 ? "\(hours) h" : "\(hours) h \(rest) min"
    }
}
