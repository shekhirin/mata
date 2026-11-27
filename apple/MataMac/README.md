# MataMac

The macOS app (macOS 14+, Apple silicon): keyboard-first study, deck sidebar, card
browser, add/edit notes, `.apkg`/`.colpkg` import, Anki Sync v11, and an embedded
AnkiConnect server for Yomitan and other browser extensions. It is built on `MataUI`
(views, renderers) and `MataCoreFFIClient` (the Rust core through `MataCoreFFI`).

## Build

Inside `nix develop` (its `swift`, `xcodebuild` and `xcodegen` run against the host Xcode):

```sh
scripts/build-xcframework.sh            # MataCoreFFI.xcframework + Swift bindings
cd apple/MataMac
xcodegen generate                       # Mata.xcodeproj (generated, ignored)
xcodebuild -scheme Mata -destination 'platform=macOS' build
xcodebuild -scheme Mata -destination 'platform=macOS' test
```

A build phase copies the RWKV models (SM98 for RWKV-Instant, SM92 for RWKV-Curve) into
the app with `scripts/bundle-rwkv-model.sh`, from `MATA_RWKV_REFERENCE_DIR` (default
`~/projects/oss/anki-rwkv`). Without them a Debug build runs FSRS-5, and Settings
says so; Release builds fail (`MATA_REQUIRE_RWKV_MODELS=1`).

Debug builds are signed ad hoc; Release (archive) builds sign for the Mac App Store and
ship through TestFlight with the iOS app (same bundle ID `com.shekhirin.mata`) — see
[../README.md](../README.md#testflight).

UI tests (`MataUITests`) need macOS Automation Mode, which requires an administrator
once: `sudo automationmodetool enable-automationmode-without-authentication`.

## Keys

Space reveals the answer, then answers Good; 1–4 answer; ⌘Z undoes; E edits the note;
Esc returns to the deck overview. ⇧⌘I imports, ⇧⌘A adds a note, ⇧⌘B browses, ⌘Y syncs.

## AnkiConnect

Enabled by default on `127.0.0.1:8765` (loopback only; change the port and the origins
granted without prompting under Settings → AnkiConnect). Requests run on the collection's
own worker in Rust, so extension writes and in-app edits never race. `guiBrowse` opens
the browser with the query and `guiAddCards` opens the Add window. The menu bar item keeps
the app, and therefore the server, running after the last window closes.

## Sandbox

App Sandbox with `network.server` (AnkiConnect), `network.client` (sync, AnkiConnect
media URLs) and `files.user-selected.read-only` (importing picked or dropped packages).
The collection lives in the container's Application Support; the sync host key is kept
in the Keychain (the password is never stored): iCloud Keychain in Release, which also
adds iCloud key-value storage for settings (see
[Settings across devices](../README.md#settings-across-devices)), the file-based login
keychain in ad-hoc signed Debug builds.
