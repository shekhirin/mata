import XCTest

/// The notetype field editor against the real Rust core: add a field, see it in the note
/// editor, then remove it again.
@MainActor
final class FieldEditorUITests: XCTestCase {
    private var app: XCUIApplication!

    override func setUpWithError() throws {
        continueAfterFailure = false
        let bundle = Bundle(for: FieldEditorUITests.self)
        let fixture = try XCTUnwrap(bundle.url(forResource: "uitest-basic", withExtension: "apkg"))
        app = XCUIApplication()
        app.launchEnvironment["MATA_UITEST"] = "1"
        app.launchEnvironment["MATA_UITEST_IMPORT_B64"] = try Data(contentsOf: fixture).base64EncodedString()
        app.launch()
    }

    func testAddAndRemoveField() throws {
        let alert = app.alerts["Import complete"]
        XCTAssertTrue(alert.waitForExistence(timeout: 30), "import did not complete")
        alert.buttons["OK"].tap()

        let settings = app.navigationBars.buttons["decks.settings"]
        XCTAssertTrue(settings.waitForExistence(timeout: 10))
        settings.tap()
        let fields = app.buttons["settings.fields"]
        scrollTo(fields)
        fields.tap()
        let notetype = app.buttons["fields.notetype.Mata UI Test"]
        XCTAssertTrue(notetype.waitForExistence(timeout: 10))
        notetype.tap()
        XCTAssertTrue(app.staticTexts["Front"].waitForExistence(timeout: 10))
        XCTAssertTrue(app.staticTexts["Back"].exists)

        let name = app.textFields["fields.newName"]
        XCTAssertTrue(name.waitForExistence(timeout: 5))
        name.tap()
        name.typeText("Notes")
        app.buttons["fields.add"].tap()
        XCTAssertTrue(app.staticTexts["Notes"].waitForExistence(timeout: 10), "added field not listed")
        XCTAssertFalse(app.staticTexts["fields.error"].exists)

        app.buttons["fields.menu.Notes"].tap()
        let remove = app.buttons["Remove…"]
        XCTAssertTrue(remove.waitForExistence(timeout: 5))
        remove.tap()
        let confirm = app.buttons["Remove Field"]
        XCTAssertTrue(confirm.waitForExistence(timeout: 5), "no remove confirmation")
        confirm.tap()
        XCTAssertTrue(app.staticTexts["Notes"].waitForNonExistence(timeout: 10), "removed field still listed")
        XCTAssertTrue(app.staticTexts["Front"].exists)
    }

    private func scrollTo(_ element: XCUIElement) {
        // Settings is a long form; rows below the fold are not hittable until shown.
        for _ in 0..<8 where !(element.exists && element.isHittable) {
            app.swipeUp()
        }
        XCTAssertTrue(element.isHittable, "\(element) never scrolled into view")
    }
}
