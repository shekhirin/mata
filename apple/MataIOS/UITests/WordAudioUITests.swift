import XCTest

/// Word Audio settings and Find Audio against the real Rust core, offline: JapanesePod101
/// is removed and the only source is a closed localhost port, so the lookup must report
/// that source's error rather than hang or hide it.
@MainActor
final class WordAudioUITests: XCTestCase {
    private var app: XCUIApplication!

    override func setUpWithError() throws {
        continueAfterFailure = false
        let bundle = Bundle(for: WordAudioUITests.self)
        let fixture = try XCTUnwrap(bundle.url(forResource: "uitest-basic", withExtension: "apkg"))
        app = XCUIApplication()
        app.launchEnvironment["MATA_UITEST"] = "1"
        app.launchEnvironment["MATA_UITEST_IMPORT_B64"] = try Data(contentsOf: fixture).base64EncodedString()
        app.launch()
    }

    func testSourcesAndFindAudio() throws {
        let alert = app.alerts["Import complete"]
        XCTAssertTrue(alert.waitForExistence(timeout: 30), "import did not complete")
        alert.buttons["OK"].tap()

        // Settings ▸ Word Audio: JapanesePod101 by default; replace it with a local source.
        let settings = app.navigationBars.buttons["decks.settings"]
        XCTAssertTrue(settings.waitForExistence(timeout: 10))
        settings.tap()
        let wordAudio = app.buttons["settings.wordAudio"]
        scrollTo(wordAudio)
        wordAudio.tap()
        let jpod = app.staticTexts["JapanesePod101"]
        XCTAssertTrue(jpod.waitForExistence(timeout: 10))
        jpod.press(forDuration: 1)
        let remove = app.buttons["Remove"]
        XCTAssertTrue(remove.waitForExistence(timeout: 5))
        remove.tap()
        XCTAssertTrue(jpod.waitForNonExistence(timeout: 5))
        XCTAssertTrue(app.buttons["Add JapanesePod101"].exists)

        app.buttons["wordAudio.addSource"].tap()
        let name = app.textFields["wordAudio.sourceName"]
        XCTAssertTrue(name.waitForExistence(timeout: 5))
        name.tap()
        name.typeText("Local")
        let url = app.textFields["wordAudio.sourceURL"]
        url.tap()
        url.press(forDuration: 1.2)
        if app.menuItems["Select All"].waitForExistence(timeout: 2) { app.menuItems["Select All"].tap() }
        url.typeText("http://127.0.0.1:9/a.mp3")
        let addSource = app.navigationBars.buttons["Add"]
        XCTAssertFalse(addSource.isEnabled, "a URL without {term} must not be saved")
        url.typeText("?w={term}")
        XCTAssertTrue(addSource.isEnabled)
        addSource.tap()
        XCTAssertTrue(app.staticTexts["Local"].waitForExistence(timeout: 5))

        // Make the fixture's Back field hold audio.
        app.navigationBars.buttons.element(boundBy: 0).tap()
        let fields = app.buttons["settings.fields"]
        scrollTo(fields)
        fields.tap()
        let notetype = app.buttons["fields.notetype.Mata UI Test"]
        XCTAssertTrue(notetype.waitForExistence(timeout: 10))
        notetype.tap()
        let menu = app.buttons["fields.menu.Back"]
        XCTAssertTrue(menu.waitForExistence(timeout: 10))
        menu.tap()
        // The kinds are listed in the field's menu itself.
        let audio = app.buttons["Audio"]
        XCTAssertTrue(audio.waitForExistence(timeout: 5))
        audio.tap()
        XCTAssertTrue(app.staticTexts["Audio"].waitForExistence(timeout: 10), "Back is not an Audio field")

        // Back to Today (Mata UI Test → Fields → Settings → Today), then study and edit.
        for _ in 0..<3 {
            app.navigationBars.buttons.element(boundBy: 0).tap()
        }
        let deck = app.buttons["deck.iOS UI Test"]
        XCTAssertTrue(deck.waitForExistence(timeout: 10))
        deck.tap()
        let study = app.buttons["study.start"]
        XCTAssertTrue(study.waitForExistence(timeout: 10))
        study.tap()
        let edit = app.buttons["study.edit"]
        XCTAssertTrue(edit.waitForExistence(timeout: 15))
        XCTAssertTrue(app.buttons["Show Answer"].waitForExistence(timeout: 15))
        edit.tap()
        let find = app.buttons["noteEditor.findAudio.Back"]
        XCTAssertTrue(find.waitForExistence(timeout: 10), "no Find Audio on the Audio field")
        XCTAssertFalse(app.buttons["noteEditor.findAudio.Front"].exists)
        find.tap()

        XCTAssertTrue(app.navigationBars["Find Audio"].waitForExistence(timeout: 10))
        XCTAssertNotNil(["山", "猫", "犬"].first { app.staticTexts[$0].exists }, "the sheet does not show the word")
        XCTAssertTrue(app.staticTexts["Local"].waitForExistence(timeout: 30), "no result for the Local source")
        XCTAssertTrue(app.staticTexts["Searching…"].waitForNonExistence(timeout: 30))
        let shot = XCTAttachment(screenshot: app.screenshot())
        shot.name = "word-audio-find"
        shot.lifetime = .keepAlways
        add(shot)
        app.navigationBars["Find Audio"].buttons["Cancel"].tap()
        XCTAssertTrue(app.navigationBars["Edit Note"].waitForExistence(timeout: 5))
    }

    private func scrollTo(_ element: XCUIElement) {
        for _ in 0..<8 where !(element.exists && element.isHittable) {
            app.swipeUp()
        }
        XCTAssertTrue(element.isHittable, "\(element) never scrolled into view")
    }
}
