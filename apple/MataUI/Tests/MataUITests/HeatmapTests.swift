import Foundation
import Testing
@testable import MataUI

private func utc(_ iso: String) throws -> Date {
    try Date(iso, strategy: .iso8601)
}

/// London with a 7am rollover; the clocks went back at 02:00 BST on 2026-10-25.
private func london() throws -> Calendar {
    var calendar = Calendar(identifier: .gregorian)
    calendar.timeZone = try #require(TimeZone(identifier: "Europe/London"))
    return calendar
}

@Suite struct StudyCalendarTests {
    @Test func daysStartAtTheLocalRolloverAcrossDST() throws {
        let study = StudyCalendar(calendar: try london(), rolloverHour: 7)
        // 07:30 BST belongs to that day, not the one before (as fixed 24-hour days from a
        // GMT rollover would have it).
        #expect(try study.dayStart(containing: utc("2026-10-12T06:30:00Z")) == utc("2026-10-12T06:00:00Z"))
        #expect(try study.dayStart(containing: utc("2026-10-12T05:59:00Z")) == utc("2026-10-11T06:00:00Z"))
        // The day the clocks went back is 25 hours long.
        let longDay = try utc("2026-10-24T06:00:00Z")
        #expect(try study.dayStart(containing: utc("2026-10-25T06:30:00Z")) == longDay)
        #expect(try study.dayStart(longDay, offsetBy: 1) == utc("2026-10-25T07:00:00Z"))
        #expect(try study.dayStart(utc("2026-11-27T07:00:00Z"), offsetBy: -46) == utc("2026-10-12T06:00:00Z"))
        #expect(study.days(from: longDay, to: try utc("2026-10-26T07:00:00Z")) == 2)
    }
}

@Suite struct ReviewActivityTests {
    let start = Date(timeIntervalSince1970: 1_700_000_000)

    func activity(
        _ counts: [Int], cardsLeft: [Int?]? = nil, answerMs: [Int?]? = nil, streakBeforeToday: Int = 0,
        todayStart: Date? = nil
    ) throws -> ReviewActivity {
        try ReviewActivity(
            todayStart: todayStart ?? start, rolloverHour: 7, dailyReviews: counts, dailyCardsLeft: cardsLeft,
            dailyAnswerMs: answerMs, streakBeforeToday: streakBeforeToday
        )
    }

    @Test func aPickedDayCarriesItsDateAndCounts() throws {
        let calendar = try london()
        let todayStart = try StudyCalendar(calendar: calendar, rolloverHour: 7).dayStart(containing: start)
        let days = try activity([4, 9, 2], cardsLeft: [0, 3, nil], answerMs: [30_000, 95_000, 8_000], todayStart: todayStart)
        let yesterday = try #require(try days.day(daysAgo: 1, in: calendar))
        #expect(yesterday == ReviewDay(start: todayStart - 86_400, reviews: 9, cardsLeft: 3, answerMs: 95_000))
        #expect(days.todayAnswerMs == 8_000)
        #expect(try days.day(daysAgo: 0, in: calendar)?.cardsLeft == nil)
        #expect(try days.day(daysAgo: 3, in: calendar) == nil)
    }

    @Test func pointsPickTheDayUnderThem() throws {
        // A 2pt margin, then 7 rows of 10pt cells with 2pt gaps: 86pt tall. 3 weeks (34pt)
        // fit 42pt, centred at x 4.
        let geometry = try #require(HeatmapGeometry(size: CGSize(width: 42, height: 86), spacing: 2, todayRow: 2))
        #expect(geometry.layout.weeks == 3)
        #expect((geometry.originX, geometry.originY) == (4, 2))
        // The outline reaches into the gaps but not past the margin, even on the edge rows.
        let top = geometry.rect(column: 0, row: 0).insetBy(dx: -geometry.outlineWidth, dy: -geometry.outlineWidth)
        let bottom = geometry.rect(column: 0, row: 6).insetBy(dx: -geometry.outlineWidth, dy: -geometry.outlineWidth)
        #expect(top.minY >= 0 && bottom.maxY <= 86)
        // Rightmost column, today's row: today. One row up: yesterday.
        #expect(geometry.daysAgo(at: CGPoint(x: 31, y: 31)) == 0)
        #expect(geometry.daysAgo(at: CGPoint(x: 31, y: 19)) == 1)
        // The rest of this week is not drawn, and nothing lies outside the grid.
        #expect(geometry.daysAgo(at: CGPoint(x: 31, y: 43)) == nil)
        #expect(geometry.daysAgo(at: CGPoint(x: 2, y: 7)) == nil)
        #expect(geometry.daysAgo(at: CGPoint(x: 7, y: 7)) == 2 * 7 + 2)
        #expect(HeatmapGeometry(size: CGSize(width: 40, height: 9), spacing: 2, todayRow: 0) == nil)
    }

    @Test func daysThatLeftCardsAreMarked() throws {
        // Oldest first; today (last) is marked by what it has left so far.
        let days = try activity([1, 1, 5, 5, 0, 3, 2], cardsLeft: [4, 0, 9, nil, 7, 0, 6])
        #expect((0..<7).map { days.mark(daysAgo: $0) } == [.unfinished(completion: 0.25), nil, nil, nil, .unfinished(completion: 5.0 / 14), nil, .oneCard])
        #expect(try activity([3], cardsLeft: [0]).mark(daysAgo: 0) == nil)
        #expect(try activity([1], cardsLeft: [5]).mark(daysAgo: 0) == .oneCard)
        #expect(try activity([3], cardsLeft: [nil]).mark(daysAgo: 0) == nil)
        #expect(days.mark(daysAgo: 7) == nil)
        #expect(throws: ReviewActivity.Failure.misalignedCardsLeft(reviews: 2, cardsLeft: 1)) {
            try activity([1, 2], cardsLeft: [0])
        }
    }

    @Test func cardsLeftShiftWithTheDays() throws {
        let calendar = try london()
        let todayStart = try StudyCalendar(calendar: calendar, rolloverHour: 7).dayStart(containing: start)
        let snapshot = try activity([1, 2, 3], cardsLeft: [5, 0, 2], todayStart: todayStart)
        let later = try snapshot.asOf(todayStart + 86_400 + 60, in: calendar)
        #expect(later.dailyCardsLeft == [0, 2, nil])
        #expect(later.mark(daysAgo: 1) == .unfinished(completion: 0.6))
    }

    @Test func answerTimeShiftsWithTheDays() throws {
        let calendar = try london()
        let todayStart = try StudyCalendar(calendar: calendar, rolloverHour: 7).dayStart(containing: start)
        let snapshot = try activity([1, 2, 3], answerMs: [5_000, nil, 9_000], todayStart: todayStart)
        let later = try snapshot.asOf(todayStart + 86_400 + 60, in: calendar)
        #expect(later.dailyAnswerMs == [nil, 9_000, 0])
        #expect(later.todayAnswerMs == 0)
        #expect(throws: ReviewActivity.Failure.misalignedAnswerTime(reviews: 2, answerTime: 3)) {
            try activity([1, 2], answerMs: [0, 0, 0])
        }
    }

    @Test func studyTimeReadsInTheLargestUsefulUnit() {
        #expect(StudyTimeLabel.format(ms: 0) == "0 s")
        #expect(StudyTimeLabel.format(ms: 40_400) == "40 s")
        #expect(StudyTimeLabel.format(ms: 59_499) == "59 s")
        #expect(StudyTimeLabel.format(ms: 59_500) == "1 min")
        #expect(StudyTimeLabel.format(ms: 18 * 60_000 + 29_000) == "18 min")
        #expect(StudyTimeLabel.format(ms: 59 * 60_000 + 30_000) == "1 h")
        #expect(StudyTimeLabel.format(ms: 65 * 60_000) == "1 h 5 min")
    }

    @Test func snapshotsFromBeforeCardsLeftDecodeAsUnknown() throws {
        let old = #"{"todayStart":1700000000,"rolloverHour":7,"dailyReviews":[1,2],"streakBeforeToday":0}"#
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .secondsSince1970
        let decoded = try decoder.decode(ReviewActivity.self, from: Data(old.utf8))
        #expect(decoded.dailyCardsLeft == [nil, nil])
        #expect(decoded.dailyAnswerMs == [nil, nil])
        #expect(decoded.todayAnswerMs == nil)
    }

    @Test func laterDaysShiftHistoryAndStartEmpty() throws {
        let calendar = try london()
        let todayStart = try StudyCalendar(calendar: calendar, rolloverHour: 7).dayStart(containing: start)
        let snapshot = try activity([1, 2, 3, 4], streakBeforeToday: 3, todayStart: todayStart)
        #expect(try snapshot.asOf(todayStart + 3_600, in: calendar) == snapshot)
        let twoDaysLater = try snapshot.asOf(todayStart + 2 * 86_400 + 60, in: calendar)
        #expect(twoDaysLater.dailyReviews == [3, 4, 0, 0])
        #expect(twoDaysLater.todayStart == todayStart + 2 * 86_400)
        #expect(twoDaysLater.currentStreak == 0)
        #expect(try snapshot.asOf(todayStart + 30 * 86_400, in: calendar).dailyReviews == [0, 0, 0, 0])
    }

    @Test func aSnapshotCarriesItsStreakAcrossTheClocksGoingBack() throws {
        let calendar = try london()
        let snapshot = try activity([5, 2], streakBeforeToday: 700, todayStart: try utc("2026-10-24T06:00:00Z"))
        // 06:30 GMT on the 25th is still the 24th's study day.
        #expect(try snapshot.asOf(utc("2026-10-25T06:30:00Z"), in: calendar) == snapshot)
        let nextDay = try snapshot.asOf(utc("2026-10-25T07:30:00Z"), in: calendar)
        #expect(nextDay.todayStart == (try utc("2026-10-25T07:00:00Z")))
        #expect(nextDay.dailyReviews == [2, 0])
        #expect(nextDay.currentStreak == 701, "today unstudied so far keeps the streak")
        #expect(try snapshot.nextDayStart(in: calendar) == utc("2026-10-25T07:00:00Z"))
        let unstudied = try activity([5, 0], streakBeforeToday: 700, todayStart: try utc("2026-10-24T06:00:00Z"))
        #expect(try unstudied.asOf(utc("2026-10-25T07:30:00Z"), in: calendar).currentStreak == 0)
    }

    @Test func streakSurvivesAnUnstudiedToday() throws {
        #expect(try activity([5, 1], streakBeforeToday: 700).currentStreak == 701)
        #expect(try activity([5, 0], streakBeforeToday: 700).currentStreak == 700)
        #expect(try activity([0], streakBeforeToday: 0).currentStreak == 0)
        #expect(try activity([]).currentStreak == 0)
    }

}

@Suite struct WidgetSnapshotTests {
    let due = StudyCounts(newCount: 10, learnCount: 2, reviewCount: 30)
    let dueNextDay = StudyCounts(newCount: 20, learnCount: 1, reviewCount: 45)

    func snapshot(todayStart: Date) throws -> WidgetSnapshot {
        WidgetSnapshot(
            activity: try ReviewActivity(todayStart: todayStart, rolloverHour: 7, dailyReviews: [3, 4], streakBeforeToday: 1),
            due: due,
            dueNextDay: dueNextDay
        )
    }

    @Test func dueCardsTurnOverOnceAndThenAreUnknown() throws {
        let calendar = try london()
        // The 25-hour day the clocks went back: 06:30 GMT on the 25th is still the 24th.
        let snapshot = try snapshot(todayStart: try utc("2026-10-24T06:00:00Z"))
        let sameDay = try snapshot.asOf(utc("2026-10-25T06:30:00Z"), in: calendar)
        #expect(sameDay == WidgetDay(activity: snapshot.activity, due: due))
        let nextDay = try snapshot.asOf(utc("2026-10-25T07:00:00Z"), in: calendar)
        #expect(nextDay.due == dueNextDay)
        #expect(nextDay.activity.dailyReviews == [4, 0])
        #expect(try snapshot.asOf(utc("2026-10-26T07:00:00Z"), in: calendar).due == nil)
    }

    @Test func aClockBeforeTheSnapshotKeepsItsDay() throws {
        let snapshot = try snapshot(todayStart: try utc("2026-10-24T06:00:00Z"))
        #expect(try snapshot.asOf(utc("2026-10-20T12:00:00Z"), in: london()).due == due)
    }

    @Test func storeRoundTrips() throws {
        let url = FileManager.default.temporaryDirectory.appending(path: "widget-\(UUID().uuidString).json")
        defer { try? FileManager.default.removeItem(at: url) }
        let store = WidgetSnapshotStore(url: url)
        #expect(try store.load() == nil)
        let snapshot = try snapshot(todayStart: Date(timeIntervalSince1970: 1_700_000_000))
        try store.save(snapshot)
        #expect(try store.load() == snapshot)
    }
}

@Suite struct HeatmapLayoutTests {
    @Test func todayIsInTheLastColumnAndLaterDaysAreBlank() {
        // Today is a Wednesday in a Sunday-first calendar: row 3.
        let layout = HeatmapLayout(weeks: 2, todayRow: 3)
        #expect(layout.daysAgo(column: 1, row: 3) == 0)
        #expect(layout.daysAgo(column: 1, row: 0) == 3)
        #expect(layout.daysAgo(column: 1, row: 4) == nil)
        #expect(layout.daysAgo(column: 0, row: 0) == 10)
        #expect(layout.visibleDays == 11)
    }

    @Test func rowsFollowTheFirstWeekday() throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try #require(TimeZone(identifier: "UTC"))
        // 2023-11-15 was a Wednesday.
        let wednesday = Date(timeIntervalSince1970: 1_700_028_000)
        calendar.firstWeekday = 1
        #expect(HeatmapLayout.row(of: wednesday, in: calendar) == 3)
        calendar.firstWeekday = 2
        #expect(HeatmapLayout.row(of: wednesday, in: calendar) == 2)
    }

    @Test func levelsAreQuartilesOfStudiedDays() {
        let levels = HeatmapLevels(counts: [0, 1, 2, 3, 4, 5, 6, 7, 8, 100])
        #expect(levels.level(0) == 0)
        #expect(levels.level(1) == 1)
        #expect(levels.level(100) == 4)
        #expect((1...8).map(levels.level) == (1...8).map(levels.level).sorted())
        #expect(HeatmapLevels(counts: [0, 0]).level(3) == 1)
    }
}
