import XCTest

/// End-to-end on a simulator against the real Rust core: import → study → answer →
/// undo → browse. The package is handed in through the launch environment so the test
/// does not depend on the system Files picker.
@MainActor
final class StudyFlowUITests: XCTestCase {
    private var app: XCUIApplication!

    override func setUpWithError() throws {
        continueAfterFailure = false
        let bundle = Bundle(for: StudyFlowUITests.self)
        let fixture = try XCTUnwrap(bundle.url(forResource: "uitest-basic", withExtension: "apkg"))
        app = XCUIApplication()
        app.launchEnvironment["MATA_UITEST"] = "1"
        app.launchEnvironment["MATA_UITEST_IMPORT_B64"] = try Data(contentsOf: fixture).base64EncodedString()
        app.launch()
    }

    func testImportStudyAnswerUndoBrowse() throws {
        // Import result alert.
        let alert = app.alerts["Import complete"]
        XCTAssertTrue(alert.waitForExistence(timeout: 30), "import did not complete")
        XCTAssertTrue(alert.staticTexts.containing(NSPredicate(format: "label CONTAINS '3 notes'")).firstMatch.exists)
        alert.buttons["OK"].tap()
        snapshot("01-decks")

        // Open the imported deck.
        let deck = app.buttons["deck.iOS UI Test"]
        XCTAssertTrue(deck.waitForExistence(timeout: 10))
        deck.tap()

        // Question → answer.
        let show = app.buttons["Show Answer"]
        XCTAssertTrue(show.waitForExistence(timeout: 15))
        let firstQuestion = try XCTUnwrap(currentCardText())
        snapshot("02-question")
        show.tap()

        // Default pass/fail mode: only Again and Good. Good puts the new card in its
        // first learning step, which waits behind the other new cards (learn-ahead
        // cards come last), so the next card is another note.
        let good = app.buttons.containing(NSPredicate(format: "label CONTAINS 'Good'")).firstMatch
        XCTAssertTrue(good.waitForExistence(timeout: 10))
        XCTAssertFalse(app.buttons.containing(NSPredicate(format: "label CONTAINS 'Easy'")).firstMatch.exists)
        XCTAssertFalse(app.buttons.containing(NSPredicate(format: "label CONTAINS 'Hard'")).firstMatch.exists)
        snapshot("03-answer")
        good.tap()

        // The next card is a different note.
        XCTAssertTrue(show.waitForExistence(timeout: 10))
        let secondQuestion = try XCTUnwrap(currentCardText())
        XCTAssertNotEqual(firstQuestion, secondQuestion)

        // Undo brings the first card back.
        let undo = app.buttons["study.undo"]
        XCTAssertTrue(undo.isEnabled)
        undo.tap()
        XCTAssertTrue(app.staticTexts[firstQuestion].waitForExistence(timeout: 10))
        XCTAssertFalse(app.staticTexts[secondQuestion].exists)
        XCTAssertFalse(app.buttons["study.undo"].isEnabled)

        // Tap zones (AnkiMobile): tapping the card shows the answer, tapping its right
        // half answers Good and moves on.
        let cardArea = app.staticTexts[firstQuestion]
        cardArea.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5)).tap()
        XCTAssertTrue(app.buttons.containing(NSPredicate(format: "label CONTAINS 'Good'")).firstMatch.waitForExistence(timeout: 10),
                      "tapping the question should show the answer")
        app.coordinate(withNormalizedOffset: CGVector(dx: 0.85, dy: 0.45)).tap()
        XCTAssertTrue(show.waitForExistence(timeout: 10), "tapping the right half should answer Good")
        XCTAssertTrue(app.buttons["study.undo"].isEnabled)

        // Browser lists the imported notes.
        app.navigationBars.buttons.element(boundBy: 0).tap()
        app.tabBars.buttons["Browse"].tap()
        XCTAssertTrue(app.staticTexts["山"].waitForExistence(timeout: 10))
        XCTAssertTrue(app.staticTexts["猫"].exists)
        XCTAssertTrue(app.staticTexts["犬"].exists)
        snapshot("04-browse")
    }

    /// The question side of the fixture is one CJK character from the Front field.
    private func currentCardText() -> String? {
        for candidate in ["猫", "犬", "山"] where app.staticTexts[candidate].waitForExistence(timeout: 2) {
            return candidate
        }
        return nil
    }

    private func snapshot(_ name: String) {
        let attachment = XCTAttachment(screenshot: app.screenshot())
        attachment.name = name
        attachment.lifetime = .keepAlways
        add(attachment)
    }
}
