import Foundation
import Testing
@testable import MataUI

@Suite struct ReviewActivityTests {
    let start = Date(timeIntervalSince1970: 1_700_000_000)

    @Test func laterDaysShiftHistoryAndStartEmpty() {
        let activity = ReviewActivity(todayStart: start, dailyReviews: [1, 2, 3, 4])
        #expect(activity.asOf(start + 3_600) == activity)
        let twoDaysLater = activity.asOf(start + 2 * 86_400 + 60)
        #expect(twoDaysLater.dailyReviews == [3, 4, 0, 0])
        #expect(twoDaysLater.todayStart == start + 2 * 86_400)
        #expect(activity.asOf(start + 30 * 86_400).dailyReviews == [0, 0, 0, 0])
    }

    @Test func streakSurvivesAnUnstudiedToday() {
        #expect(ReviewActivity(todayStart: start, dailyReviews: [5, 0, 2, 3, 1]).currentStreak == 3)
        #expect(ReviewActivity(todayStart: start, dailyReviews: [5, 0, 2, 3, 0]).currentStreak == 2)
        #expect(ReviewActivity(todayStart: start, dailyReviews: [5, 0, 0]).currentStreak == 0)
        #expect(ReviewActivity(todayStart: start, dailyReviews: []).currentStreak == 0)
    }

    @Test func storeRoundTrips() throws {
        let url = FileManager.default.temporaryDirectory.appending(path: "activity-\(UUID().uuidString).json")
        defer { try? FileManager.default.removeItem(at: url) }
        let store = ReviewActivityStore(url: url)
        #expect(try store.load() == nil)
        let activity = ReviewActivity(todayStart: start, dailyReviews: [0, 7])
        try store.save(activity)
        #expect(try store.load() == activity)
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
