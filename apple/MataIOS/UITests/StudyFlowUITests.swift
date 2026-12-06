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
        // Today counts the whole collection: the fixture's three new cards.
        XCTAssertTrue(app.staticTexts["study.dueCount"].waitForExistence(timeout: 10))
        XCTAssertEqual(app.staticTexts["study.dueCount"].label, "3")
        XCTAssertFalse(app.tabBars.firstMatch.exists, "Today should not show a tab bar")
        snapshot("01-decks")

        // Open the imported deck's page, then study it.
        let deck = app.buttons["deck.iOS UI Test"]
        XCTAssertTrue(deck.waitForExistence(timeout: 10))
        deck.tap()
        XCTAssertTrue(app.navigationBars["iOS UI Test"].waitForExistence(timeout: 10))
        let study = app.buttons["study.start"]
        XCTAssertTrue(study.waitForExistence(timeout: 10))
        study.tap()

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

        // The deck's statistics open on the deck: today's chart of the answers that
        // stuck, and the heatmap counting them and the seconds they took.
        app.navigationBars.buttons.element(boundBy: 0).tap()
        let stats = app.buttons["decks.stats"]
        XCTAssertTrue(stats.waitForExistence(timeout: 10))
        stats.tap()
        XCTAssertTrue(app.navigationBars["Statistics"].waitForExistence(timeout: 10))
        XCTAssertTrue(app.buttons["stats.deck"].waitForExistence(timeout: 10))
        XCTAssertTrue(app.buttons["stats.deck"].label.contains("iOS UI Test"), app.buttons["stats.deck"].label)
        XCTAssertEqual(app.staticTexts["stats.day"].label, "Today")
        XCTAssertTrue(app.otherElements["stats.chart"].waitForExistence(timeout: 10), "no study-day chart")
        XCTAssertFalse(app.buttons["stats.nextDay"].isEnabled)
        let caption = app.staticTexts["activity.caption"]
        if !caption.waitForExistence(timeout: 5) { app.swipeUp() }
        let studied = NSPredicate(format: "label MATCHES '1 today · [0-9]+ s · 1-day streak'")
        wait(for: [expectation(for: studied, evaluatedWith: caption)], timeout: 10)
        snapshot("04-stats")

        // Yesterday has nothing to chart.
        if !app.buttons["stats.previousDay"].isHittable { app.swipeDown() }
        app.buttons["stats.previousDay"].tap()
        XCTAssertTrue(app.staticTexts["stats.noAnswers"].waitForExistence(timeout: 10))
        XCTAssertEqual(app.staticTexts["stats.day"].label, "Yesterday")

        // Browser lists the imported notes.
        app.navigationBars.buttons.element(boundBy: 0).tap()
        app.navigationBars.buttons.element(boundBy: 0).tap()
        let browse = app.navigationBars.buttons["decks.browse"]
        XCTAssertTrue(browse.waitForExistence(timeout: 10))
        browse.tap()
        XCTAssertTrue(app.staticTexts["山"].waitForExistence(timeout: 10))
        XCTAssertTrue(app.staticTexts["猫"].exists)
        XCTAssertTrue(app.staticTexts["犬"].exists)
        snapshot("05-browse")
    }

    /// Long-press a deck → Delete… → confirm: the deck leaves the list and its cards the
    /// collection.
    func testDeleteDeckFromContextMenu() throws {
        let alert = app.alerts["Import complete"]
        XCTAssertTrue(alert.waitForExistence(timeout: 30), "import did not complete")
        alert.buttons["OK"].tap()

        let deck = app.buttons["deck.iOS UI Test"]
        XCTAssertTrue(deck.waitForExistence(timeout: 10))
        deck.press(forDuration: 1.0)
        let delete = app.buttons["Delete…"]
        XCTAssertTrue(delete.waitForExistence(timeout: 5), "context menu has no Delete…")
        delete.tap()

        let confirm = app.buttons["Delete"]
        XCTAssertTrue(confirm.waitForExistence(timeout: 5), "no delete confirmation")
        snapshot("05-delete-confirm")
        confirm.tap()

        XCTAssertTrue(deck.waitForNonExistence(timeout: 10), "deck still listed after deleting")
        let browse = app.navigationBars.buttons["decks.browse"]
        XCTAssertTrue(browse.waitForExistence(timeout: 5))
        browse.tap()
        XCTAssertFalse(app.staticTexts["山"].waitForExistence(timeout: 3), "deleted deck's cards remain")
    }

    /// Deleting Default removes its subdecks and hides it, as Anki's deck list does,
    /// instead of leaving it listed so the deletion looks like it did nothing.
    func testDeleteDefaultDeckHidesIt() throws {
        let alert = app.alerts["Import complete"]
        XCTAssertTrue(alert.waitForExistence(timeout: 30), "import did not complete")
        alert.buttons["OK"].tap()
        let defaultDeck = app.buttons["deck.Default"]
        XCTAssertFalse(defaultDeck.exists, "an empty Default is hidden next to another deck")

        app.navigationBars.buttons["Add"].tap()
        app.buttons["New Deck"].tap()
        let newDeck = app.alerts["New Deck"]
        XCTAssertTrue(newDeck.waitForExistence(timeout: 5))
        newDeck.textFields.firstMatch.typeText("Default::Sub")
        newDeck.buttons["Create"].tap()
        XCTAssertTrue(defaultDeck.waitForExistence(timeout: 10), "Default with a subdeck is listed")

        defaultDeck.press(forDuration: 1.0)
        app.buttons["Delete…"].tap()
        let confirm = app.buttons["Delete"]
        XCTAssertTrue(confirm.waitForExistence(timeout: 5), "no delete confirmation")
        confirm.tap()

        XCTAssertTrue(defaultDeck.waitForNonExistence(timeout: 10), "Default still listed after deleting it")
        XCTAssertFalse(app.buttons["deck.Default::Sub"].exists)
        XCTAssertTrue(app.buttons["deck.iOS UI Test"].exists)
    }

    /// Pausing the only deck in its options sheet leaves Today with nothing due, while the
    /// deck's own page still offers it.
    func testPausedDeckLeavesToday() throws {
        let alert = app.alerts["Import complete"]
        XCTAssertTrue(alert.waitForExistence(timeout: 30), "import did not complete")
        alert.buttons["OK"].tap()

        app.buttons["deck.iOS UI Test"].tap()
        let options = app.buttons["deck.options"]
        XCTAssertTrue(options.waitForExistence(timeout: 10))
        options.tap()
        let include = app.switches["deckOptions.include"]
        XCTAssertTrue(include.waitForExistence(timeout: 5))
        snapshot("06-deck-options")
        // The switch's hit area is its trailing knob; tapping the label row may miss it.
        include.coordinate(withNormalizedOffset: CGVector(dx: 0.95, dy: 0.5)).tap()
        let off = expectation(for: NSPredicate(format: "value == '0'"), evaluatedWith: include)
        wait(for: [off], timeout: 5)
        app.buttons["deckOptions.done"].tap()
        XCTAssertTrue(app.buttons["study.start"].waitForExistence(timeout: 10), "the deck itself stays studyable")

        app.navigationBars.buttons.element(boundBy: 0).tap()
        XCTAssertTrue(app.staticTexts["study.caughtUp"].waitForExistence(timeout: 10), "Today still counts the paused deck")
        XCTAssertTrue(app.staticTexts.containing(NSPredicate(format: "label BEGINSWITH 'Paused'")).firstMatch.exists)
    }

    /// Tapping a heatmap day shows its numbers, holding and sliding scrubs across days, and
    /// a tap outside the heatmap goes back to today's summary.
    func testHeatmapPicksDays() throws {
        let alert = app.alerts["Import complete"]
        XCTAssertTrue(alert.waitForExistence(timeout: 30), "import did not complete")
        alert.buttons["OK"].tap()
        let stats = app.buttons["decks.stats"]
        XCTAssertTrue(stats.waitForExistence(timeout: 10))
        stats.tap()
        let heatmap = app.otherElements["activity.heatmap"]
        let caption = app.staticTexts["activity.caption"]
        XCTAssertTrue(heatmap.waitForExistence(timeout: 10))
        if !heatmap.isHittable { app.swipeUp() }
        XCTAssertTrue(caption.label.contains("today"), caption.label)

        heatmap.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5)).tap()
        let picked = caption.label
        XCTAssertTrue(picked.contains("review") && !picked.contains("today"), picked)
        XCTAssertFalse(picked.contains("Mon") || picked.contains("Sat"), "no weekday: \(picked)")

        heatmap.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5))
            .press(forDuration: 0.6, thenDragTo: heatmap.coordinate(withNormalizedOffset: CGVector(dx: 0.15, dy: 0.5)))
        XCTAssertNotEqual(caption.label, picked, "sliding should move the pick to an earlier week")
        XCTAssertFalse(caption.label.contains("today"), caption.label)
        snapshot("07-heatmap-scrub")

        app.staticTexts["stats.day"].tap()
        XCTAssertTrue(caption.label.contains("today"), "a tap outside should clear the pick: \(caption.label)")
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
