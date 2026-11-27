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

/// Answers per study day, oldest first, for a review heatmap; the last entry is the study
/// day that began at `todayStart` (the collection's rollover hour, not midnight).
public struct ReviewActivity: Codable, Sendable, Equatable {
    public var todayStart: Date
    public var rolloverHour: Int
    public var dailyReviews: [Int]
    /// Consecutive studied days ending yesterday, over the whole history: the heatmap's
    /// window is only what fits on screen.
    public var streakBeforeToday: Int

    public init(todayStart: Date, rolloverHour: Int, dailyReviews: [Int], streakBeforeToday: Int) {
        self.todayStart = todayStart
        self.rolloverHour = rolloverHour
        self.dailyReviews = dailyReviews
        self.streakBeforeToday = streakBeforeToday
    }

    public var today: Int { dailyReviews.last ?? 0 }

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
        let kept = dailyReviews.dropFirst(min(elapsed, dailyReviews.count))
        let padding = Array(repeating: 0, count: dailyReviews.count - kept.count)
        return ReviewActivity(
            todayStart: nowStart,
            rolloverHour: rolloverHour,
            dailyReviews: kept + padding,
            // Only the snapshot's today can join the streak; every later day is unstudied.
            streakBeforeToday: elapsed == 1 && today > 0 ? currentStreak : 0
        )
    }

    private func study(_ calendar: Calendar) -> StudyCalendar {
        StudyCalendar(calendar: calendar, rolloverHour: rolloverHour)
    }
}

/// The snapshot the app shares with its widgets through their App Group container: the
/// widget extension cannot open the collection itself (SQLite and the Rust core stay in the
/// app), so the app rewrites this small file whenever reviews may have changed.
public struct ReviewActivityStore: Sendable {
    public static let appGroup = "group.com.shekhirin.mata"
    public let url: URL

    public init(url: URL) {
        self.url = url
    }

    /// The store in the App Group container; `nil` when the process lacks the entitlement
    /// (macOS, tests).
    public static var shared: ReviewActivityStore? {
        FileManager.default
            .containerURL(forSecurityApplicationGroupIdentifier: appGroup)
            .map { ReviewActivityStore(url: $0.appending(path: "review-activity.json")) }
    }

    /// `nil` until the app has written a snapshot.
    public func load() throws -> ReviewActivity? {
        guard FileManager.default.fileExists(atPath: url.path(percentEncoded: false)) else { return nil }
        return try Self.decoder.decode(ReviewActivity.self, from: Data(contentsOf: url))
    }

    public func save(_ activity: ReviewActivity) throws {
        try Self.encoder.encode(activity).write(to: url, options: .atomic)
    }

    private static let encoder: JSONEncoder = {
        let encoder = JSONEncoder()
        encoder.dateEncodingStrategy = .secondsSince1970
        return encoder
    }()

    private static let decoder: JSONDecoder = {
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .secondsSince1970
        return decoder
    }()
}
