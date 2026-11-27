import Foundation

/// Answers per study day, oldest first, for a review heatmap; the last entry is the study
/// day that began at `todayStart` (the collection's rollover hour, not midnight).
public struct ReviewActivity: Codable, Sendable, Equatable {
    public var todayStart: Date
    public var dailyReviews: [Int]

    public init(todayStart: Date, dailyReviews: [Int]) {
        self.todayStart = todayStart
        self.dailyReviews = dailyReviews
    }

    /// The core's study days are fixed 24-hour spans from the rollover in the zone the app
    /// last reported, so day arithmetic here is fixed-length too.
    static let dayLength: TimeInterval = 86_400

    public var today: Int { dailyReviews.last ?? 0 }

    /// When the next study day starts, so a widget knows when today's cell goes stale.
    public var nextDayStart: Date { todayStart + Self.dayLength }

    /// The same history seen from `now`: study days that began since the snapshot was
    /// taken have no answers yet (the app records them when it next runs).
    public func asOf(_ now: Date) -> ReviewActivity {
        let elapsed = Int((now.timeIntervalSince(todayStart) / Self.dayLength).rounded(.down))
        guard elapsed > 0 else { return self }
        let kept = dailyReviews.dropFirst(min(elapsed, dailyReviews.count))
        let padding = Array(repeating: 0, count: dailyReviews.count - kept.count)
        return ReviewActivity(
            todayStart: todayStart + TimeInterval(elapsed) * Self.dayLength,
            dailyReviews: kept + padding
        )
    }

    /// Consecutive study days with answers up to today. A day without answers yet still
    /// counts as "today" for the streak (as the Review Heatmap add-on shows it), so the
    /// streak only breaks once a whole day passes unstudied.
    public var currentStreak: Int {
        let counted = dailyReviews.last == 0 ? dailyReviews.dropLast() : dailyReviews[...]
        return counted.reversed().prefix { $0 > 0 }.count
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
