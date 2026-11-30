import XCTest

/// Launch → import a synthetic deck → study → answer → undo, through the real app.
final class StudyFlowUITests: XCTestCase {
    override func setUp() {
        continueAfterFailure = false
    }

    /// Right-click a sidebar deck → Delete… → confirm: the deck leaves the sidebar.
    @MainActor
    func testDeleteDeckFromContextMenu() throws {
        let fixture = try XCTUnwrap(
            Bundle(for: Self.self).url(forResource: "uitest-basic", withExtension: "apkg"),
            "fixture missing from the UI test bundle"
        )
        let app = XCUIApplication()
        app.launchEnvironment["MATA_UI_TEST"] = "1"
        app.launchEnvironment["MATA_UI_TEST_SEED_APKG"] = try Data(contentsOf: fixture).base64EncodedString()
        app.launch()

        let deck = app.descendants(matching: .any)["deck.UITest"]
        XCTAssertTrue(deck.waitForExistence(timeout: 20), "imported deck should appear in the sidebar")
        deck.rightClick()
        let delete = app.menuItems["Delete…"]
        XCTAssertTrue(delete.waitForExistence(timeout: 5), "context menu has no Delete…")
        delete.click()

        let confirm = app.buttons["Delete"]
        XCTAssertTrue(confirm.waitForExistence(timeout: 5), "no delete confirmation")
        let screenshot = XCTAttachment(screenshot: app.windows.firstMatch.screenshot())
        screenshot.name = "delete-confirm"
        screenshot.lifetime = .keepAlways
        add(screenshot)
        confirm.click()

        let gone = NSPredicate(format: "exists == false")
        expectation(for: gone, evaluatedWith: deck)
        waitForExpectations(timeout: 10)
    }

    /// A deck with subdecks folds under its disclosure triangle, and double-clicking the
    /// sidebar divider puts the sidebar back at its default width.
    @MainActor
    func testCollapseDeckAndResetSidebarWidth() throws {
        let fixture = try XCTUnwrap(
            Bundle(for: Self.self).url(forResource: "uitest-basic", withExtension: "apkg"),
            "fixture missing from the UI test bundle"
        )
        let app = XCUIApplication()
        app.launchArguments += ["-ApplePersistenceIgnoreState", "YES"]
        app.launchEnvironment["MATA_UI_TEST"] = "1"
        app.launchEnvironment["MATA_UI_TEST_SEED_APKG"] = try Data(contentsOf: fixture).base64EncodedString()
        app.launch()

        XCTAssertTrue(app.descendants(matching: .any)["deck.UITest"].waitForExistence(timeout: 20))
        app.buttons["New Deck"].firstMatch.click()
        let field = app.dialogs.textFields.firstMatch.exists ? app.dialogs.textFields.firstMatch : app.sheets.textFields.firstMatch
        XCTAssertTrue(field.waitForExistence(timeout: 5), "no New Deck prompt")
        field.click()
        field.typeText("UITest::Sub")
        app.buttons["Create"].firstMatch.click()
        let child = app.descendants(matching: .any)["deck.UITest::Sub"]
        XCTAssertTrue(child.waitForExistence(timeout: 10), "a new subdeck shows expanded")

        let triangle = app.outlines.firstMatch.disclosureTriangles.firstMatch
        XCTAssertTrue(triangle.waitForExistence(timeout: 5), "a deck with subdecks has a disclosure triangle")
        triangle.click()
        expectation(for: NSPredicate(format: "exists == false"), evaluatedWith: child)
        waitForExpectations(timeout: 5)
        triangle.click()
        XCTAssertTrue(child.waitForExistence(timeout: 5), "expanding shows the subdeck again")

        let window = app.windows.firstMatch
        let splitter = app.splitters.firstMatch
        splitter.doubleClick()
        let width = splitter.frame.minX - window.frame.minX
        XCTAssertEqual(width, 260, accuracy: 2, "double-clicking the divider restores the default sidebar width")
        XCTAssertTrue(app.buttons["deck.study"].exists, "the detail pane stays visible")
    }

    /// Deleting Default removes its subdecks and hides it, as Anki's deck list does.
    @MainActor
    func testDeleteDefaultDeckHidesIt() throws {
        let fixture = try XCTUnwrap(
            Bundle(for: Self.self).url(forResource: "uitest-basic", withExtension: "apkg"),
            "fixture missing from the UI test bundle"
        )
        let app = XCUIApplication()
        app.launchEnvironment["MATA_UI_TEST"] = "1"
        app.launchEnvironment["MATA_UI_TEST_SEED_APKG"] = try Data(contentsOf: fixture).base64EncodedString()
        app.launch()

        let imported = app.descendants(matching: .any)["deck.UITest"]
        XCTAssertTrue(imported.waitForExistence(timeout: 20), "imported deck should appear in the sidebar")
        let defaultDeck = app.descendants(matching: .any)["deck.Default"]
        XCTAssertFalse(defaultDeck.exists, "an empty Default is hidden next to another deck")

        app.buttons["New Deck"].firstMatch.click()
        let field = app.dialogs.textFields.firstMatch.exists ? app.dialogs.textFields.firstMatch : app.sheets.textFields.firstMatch
        XCTAssertTrue(field.waitForExistence(timeout: 5), "no New Deck prompt")
        field.click()
        field.typeText("Default::Sub")
        app.buttons["Create"].firstMatch.click()
        XCTAssertTrue(defaultDeck.waitForExistence(timeout: 10), "Default with a subdeck is listed")

        defaultDeck.rightClick()
        let delete = app.menuItems["Delete…"]
        XCTAssertTrue(delete.waitForExistence(timeout: 5), "context menu has no Delete…")
        delete.click()
        let confirm = app.buttons["Delete"]
        XCTAssertTrue(confirm.waitForExistence(timeout: 5), "no delete confirmation")
        confirm.click()

        let gone = NSPredicate(format: "exists == false")
        expectation(for: gone, evaluatedWith: defaultDeck)
        waitForExpectations(timeout: 10)
        XCTAssertTrue(imported.exists)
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
