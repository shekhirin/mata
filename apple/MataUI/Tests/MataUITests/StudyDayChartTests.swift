import Foundation
import Testing
@testable import MataUI

@Suite struct StudyDayChartTests {
    private let start = Date(timeIntervalSince1970: 1_800_000_000)

    private func step(
        _ minute: Double, _ rating: Rating, inScope: Bool = true, left: (Int, Int, Int)?
    ) -> StudyStep {
        StudyStep(
            answeredAt: start.addingTimeInterval(minute * 60),
            rating: rating,
            inScope: inScope,
            left: left.map { StudyCounts(newCount: $0.0, learnCount: $0.1, reviewCount: $0.2) }
        )
    }

    @Test func mapsQueuePassesAndAgainAndBreaksAtLongPauses() {
        let day = StudyDay(start: start, end: start.addingTimeInterval(86_400), steps: [
            step(0, .good, left: (5, 2, 10)),
            step(1, .again, left: (5, 3, 9)),
            step(2, .easy, inScope: false, left: (5, 3, 9)),
            // Answered in Anki: no queue, but its Good still counts and its Again sits on
            // the last recorded due count.
            step(3, .good, left: nil),
            step(4, .again, left: nil),
            step(60, .good, left: (4, 1, 6)),
        ])
        let chart = StudyDayChart(day, breakAfter: 20 * 60)
        #expect(chart.queue.map(\.due) == [12, 12, 12, 7])
        #expect(chart.queue.map(\.new) == [5, 5, 5, 4])
        #expect(chart.queue.map(\.segment) == [0, 0, 0, 1])
        // The day starts with a pass, and ends with one: nothing to pad.
        #expect(chart.passed.map(\.value) == [1, 2, 3])
        #expect(chart.passed.map(\.id) == [0, 3, 5])
        #expect(chart.passes == 3)
        #expect(chart.isolatedQueue.map(\.id) == [5])
        #expect(chart.again.map(\.value) == [12, 12])
        #expect(chart.unrecorded == 2)
        #expect(chart.queueMax(includingNew: false) == 12)
        #expect(!chart.isEmpty)
    }

    @Test func aLonePassStillDrawsAStep() {
        let day = StudyDay(start: start, end: start.addingTimeInterval(86_400), steps: [
            step(0, .again, left: (0, 1, 0)),
            step(1, .good, left: (0, 0, 0)),
            step(2, .again, inScope: false, left: (0, 0, 0)),
        ])
        let chart = StudyDayChart(day, breakAfter: 20 * 60)
        #expect(chart.passed.map(\.value) == [0, 1, 1])
        #expect(chart.passed.map(\.id) == [-1, 1, 3])
        // An Again elsewhere is not the scope's.
        #expect(chart.again.map(\.id) == [0])
        #expect(chart.isolatedQueue.isEmpty)
    }

    @Test func anEmptyDayDrawsNothing() {
        let chart = StudyDayChart(StudyDay(start: start, end: start, steps: []), breakAfter: 60)
        #expect(chart.isEmpty)
        #expect(chart.queueMax(includingNew: true) == 0)
    }

    @Test func ticksAreRoundAndCoverTheMaximum() {
        #expect(StudyDayChart.ticks(upTo: 12, about: 4) == [0, 5, 10, 15])
        #expect(StudyDayChart.ticks(upTo: 3, about: 4) == [0, 1, 2, 3])
        #expect(StudyDayChart.ticks(upTo: 400, about: 4) == [0, 100, 200, 300, 400])
        #expect(StudyDayChart.ticks(upTo: 0, about: 4) == [0])
    }
}
