import Foundation

/// What the widgets draw: the review history and the collection study's due cards.
public struct WidgetSnapshot: Codable, Sendable, Equatable {
    public var activity: ReviewActivity
    /// Left to study in the collection study on the snapshot's day (`activity.todayStart`).
    public var due: StudyCounts
    /// What the collection study holds when the next study day starts if nothing more is
    /// studied, so the widget can turn the day over without the app.
    public var dueNextDay: StudyCounts

    public init(activity: ReviewActivity, due: StudyCounts, dueNextDay: StudyCounts) {
        self.activity = activity
        self.due = due
        self.dueNextDay = dueNextDay
    }

    /// The snapshot seen from `now`. Due cards are known only through the next study day:
    /// after that, reviews have come due that only the scheduler can count.
    public func asOf(_ now: Date, in calendar: Calendar) throws -> WidgetDay {
        let aged = try activity.asOf(now, in: calendar)
        let study = StudyCalendar(calendar: calendar, rolloverHour: activity.rolloverHour)
        let due: StudyCounts? = switch study.days(from: activity.todayStart, to: aged.todayStart) {
        case ...0: self.due
        case 1: dueNextDay
        default: nil
        }
        return WidgetDay(activity: aged, due: due)
    }
}

/// One study day as a widget shows it.
public struct WidgetDay: Sendable, Equatable {
    public var activity: ReviewActivity
    /// `nil` once the snapshot is too old to know.
    public var due: StudyCounts?

    public init(activity: ReviewActivity, due: StudyCounts?) {
        self.activity = activity
        self.due = due
    }
}

/// The snapshot the app shares with its widgets through their App Group container: the
/// widget extension cannot open the collection itself (SQLite and the Rust core stay in the
/// app), so the app rewrites this small file whenever reviews or due cards may have changed.
public struct WidgetSnapshotStore: Sendable {
    public static let appGroup = "group.com.shekhirin.mata"
    public let url: URL

    public init(url: URL) {
        self.url = url
    }

    /// The store in the App Group container; `nil` when the process lacks the entitlement
    /// (macOS, tests).
    public static var shared: WidgetSnapshotStore? {
        FileManager.default
            .containerURL(forSecurityApplicationGroupIdentifier: appGroup)
            .map { WidgetSnapshotStore(url: $0.appending(path: "widget-snapshot.json")) }
    }

    /// `nil` until the app has written a snapshot.
    public func load() throws -> WidgetSnapshot? {
        guard FileManager.default.fileExists(atPath: url.path(percentEncoded: false)) else { return nil }
        return try Self.decoder.decode(WidgetSnapshot.self, from: Data(contentsOf: url))
    }

    public func save(_ snapshot: WidgetSnapshot) throws {
        try Self.encoder.encode(snapshot).write(to: url, options: .atomic)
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
