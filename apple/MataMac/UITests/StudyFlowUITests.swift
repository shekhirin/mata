import XCTest

/// Launch → import a synthetic deck → study → answer → undo, through the real app.
final class StudyFlowUITests: XCTestCase {
    override func setUp() {
        continueAfterFailure = false
    }

    @MainActor
    func testImportStudyAnswerUndo() throws {
        let fixture = try XCTUnwrap(
            Bundle(for: Self.self).url(forResource: "uitest-basic", withExtension: "apkg"),
            "fixture missing from the UI test bundle"
        )
        let app = XCUIApplication()
        // The sandboxed app cannot read the test bundle, so the package travels in the
        // environment and goes through the app's normal import path (see UITestLaunch).
        app.launchEnvironment["MATA_UI_TEST"] = "1"
        app.launchEnvironment["MATA_UI_TEST_SEED_APKG"] = try Data(contentsOf: fixture).base64EncodedString()
        app.launch()

        let deck = app.descendants(matching: .any)["deck.UITest"]
        XCTAssertTrue(deck.waitForExistence(timeout: 20), "imported deck should appear in the sidebar")
        deck.click()

        let study = app.buttons["deck.study"]
        XCTAssertTrue(study.waitForExistence(timeout: 5))
        study.click()

        let question = app.descendants(matching: .any)["study.question"]
        XCTAssertTrue(question.waitForExistence(timeout: 10), "a question should be shown")
        let firstCard = question.value as? String
        let reviewed = app.staticTexts["study.reviewedCount"]
        XCTAssertEqual(reviewed.value as? String ?? reviewed.label, "0 reviewed")

        // Space reveals, 3 answers Good — Anki's keys.
        question.typeKey(" ", modifierFlags: [])
        let answer = app.descendants(matching: .any)["study.answer"]
        XCTAssertTrue(answer.waitForExistence(timeout: 5), "Space should reveal the answer")
        answer.typeKey("3", modifierFlags: [])

        let reviewedOne = NSPredicate(format: "label == %@ OR value == %@", "1 reviewed", "1 reviewed")
        expectation(for: reviewedOne, evaluatedWith: reviewed)
        waitForExpectations(timeout: 10)
        XCTAssertTrue(question.waitForExistence(timeout: 5), "the next card should be asked")
        XCTAssertNotEqual(question.value as? String, firstCard, "answering Good moves on to another card")

        // ⌘Z undoes the answer and brings the first card back.
        question.typeKey("z", modifierFlags: .command)
        let reviewedZero = NSPredicate(format: "label == %@ OR value == %@", "0 reviewed", "0 reviewed")
        expectation(for: reviewedZero, evaluatedWith: reviewed)
        waitForExpectations(timeout: 10)
        let backToFirst = NSPredicate(format: "value == %@", firstCard ?? "")
        expectation(for: backToFirst, evaluatedWith: question)
        waitForExpectations(timeout: 10)

        let screenshot = XCTAttachment(screenshot: app.windows.firstMatch.screenshot())
        screenshot.name = "study-after-undo"
        screenshot.lifetime = .keepAlways
        add(screenshot)
    }
}
