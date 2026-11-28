# Apple clients

`MataUI/` is the shared SwiftUI package (macOS 14+, iOS 17+): design tokens, native
card renderers (Kaishi 1.5k, Lapis, Basic, Cloze), the sandboxed `WKWebView`
fallback, and the deck list / study / browser view models. It talks to the Rust core
only through the `MataCoreClient` protocol; `FakeMataCoreClient` backs previews and tests.

## Build and test

The Nix dev shell points `SDKROOT`/`DEVELOPER_DIR` at its own Apple SDK, which cannot
build Swift packages. Run Swift tooling against Xcode in a clean environment:

```sh
cd apple/MataUI
env -i HOME=$HOME PATH=/usr/bin:/bin:/usr/sbin:/sbin \
  DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer \
  xcrun swift test

env -i HOME=$HOME PATH=/usr/bin:/bin:/usr/sbin:/sbin \
  DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer \
  xcodebuild -scheme MataUI -destination 'generic/platform=iOS Simulator' build
```

## iOS app (`MataIOS/`)

The Xcode project is generated from `MataIOS/project.yml` (the `.xcodeproj` is not
committed). Inside `nix develop`:

```sh
scripts/build-xcframework.sh                      # Rust core → output/ffi; rerun after Rust changes
cd apple/MataIOS && xcodegen generate
xcodebuild -project MataIOS.xcodeproj -scheme Mata \
  -destination 'platform=iOS Simulator,name=iPhone 18 Pro' test
```

A build phase copies the RWKV-Instant model (SM98) into the app with
`scripts/bundle-rwkv-model.sh`, reading it from
`${MATA_RWKV_REFERENCE_DIR:-~/projects/oss/anki-rwkv}`. Mata has no scheduler without
it, so the build fails when the checkout is missing. Swift tests use a small synthetic
model that `scripts/build-xcframework.sh` writes to `output/ffi/test-model`.

`UITests/Fixtures/uitest-basic.apkg` is synthetic and exported by mata-core; regenerate
it with `/Library/Developer/CommandLineTools/usr/bin/python3 apple/MataIOS/scripts/make-uitest-fixture.py`
from the repo root inside `nix develop` (the e2e driver builds with the Nix toolchain).

## Settings across devices

`SharedSettings` (MataUI) mirrors what should follow the user to their other devices
through iCloud key-value storage: theme, answer buttons, scheduler, the vocab card
toggles, the sync account
(server and username), and each note type's native/HTML choice (one key per note type,
keyed by its Anki ID, applied once Anki sync brings the note type). The sync host key
travels through iCloud Keychain (`KeychainStore`, service `com.shekhirin.mata.sync`,
keyed by username), so logging in on one device logs in the others, and logging out
logs out all of them. AnkiConnect, media-sync and everything in `mata_state.db` besides
the note type choices (RWKV states, undo, sync cursors) stay per device. The cards
themselves still sync through Anki Sync (AnkiWeb or `mata-server`).

Both apps share one store because they share the bundle ID. iOS builds always carry the
`com.apple.developer.ubiquity-kvstore-identifier` entitlement (`MataIOS/Mata.entitlements`);
macOS carries it in Release only (`MataMac/Mata/MataICloud.entitlements`), because ad-hoc
signed Debug builds cannot. Info.plist `MataSharesThroughICloud` follows the same build
configuration, and builds without it, plus UI tests, keep these settings on the device.

### TestFlight

App Store Connect app "Mata SRS" (`6839800448`, `com.shekhirin.mata`, team `V3LZ43EQTP`)
ships both apps: the iOS and macOS targets share the bundle ID (a universal purchase).
Internal group "Internal" gets every build of both. App Store Connect calls go through the
[`asc`](https://github.com/rorkai/App-Store-Connect-CLI) CLI (`asc auth doctor` to check
its key). Release builds require the RWKV models (`MATA_REQUIRE_RWKV_MODELS=1`). Bump
`CURRENT_PROJECT_VERSION` (and `MARKETING_VERSION` when appropriate) in that app's
`project.yml` for every upload — App Store Connect rejects duplicate build numbers
within a platform (iOS and macOS count separately).

Signing is manual: team API keys may not use Apple's cloud-managed distribution
certificate or create development profiles, so iOS Release archives and exports sign
with the local "Apple Distribution" identity and the "Mata iOS App Store" profile, plus
"Mata iOS Widgets App Store" for the embedded `com.shekhirin.mata.widgets` extension
(macOS: "Mata macOS App Store", and the "3rd Party Mac Developer Installer" identity
signs the `.pkg`). The app and the widgets share the `group.com.shekhirin.mata` App
Group; assigning a group to a bundle ID needs the Developer Portal (web UI, or
`asc web app-groups`) and invalidates its profiles. Install profiles into Xcode's
`~/Library/Developer/Xcode/UserData/Provisioning Profiles` (`--install-dir`). To
(re)create them:

```sh
asc certificates list --certificate-type DISTRIBUTION     # note the certificate id
asc profiles create --name "Mata iOS App Store" --profile-type IOS_APP_STORE \
  --bundle N23VWZJ3PL --certificate <CERT_ID>
asc profiles download --id <PROFILE_ID> --output output/mata.mobileprovision
asc profiles local install --path output/mata.mobileprovision
asc profiles create --name "Mata iOS Widgets App Store" --profile-type IOS_APP_STORE \
  --bundle M5824YX227 --certificate <CERT_ID>
asc profiles download --id <PROFILE_ID> --output output/mata-widgets.mobileprovision
asc profiles local install --path output/mata-widgets.mobileprovision

# macOS
asc profiles create --name "Mata macOS App Store" --profile-type MAC_APP_STORE \
  --bundle N23VWZJ3PL --certificate <CERT_ID>
asc profiles download --id <PROFILE_ID> --output output/mata-mac.provisionprofile
asc profiles local install --path output/mata-mac.provisionprofile
asc bundle-ids capabilities add --bundle N23VWZJ3PL --capability ICLOUD   # once; then recreate both profiles
asc certificates create --certificate-type MAC_INSTALLER_DISTRIBUTION --generate-csr \
  --key-out output/signing/mac-installer.key --csr-out output/signing/mac-installer.csr
# then import the key and the downloaded certificate into the login keychain
```

Build, export an IPA, upload and wait for processing (inside `nix develop`):

```sh
scripts/build-xcframework.sh
cd apple/MataIOS && xcodegen generate
xcodebuild -project MataIOS.xcodeproj -scheme Mata -configuration Release \
  -destination generic/platform=iOS -archivePath ../../output/ios-archive/Mata.xcarchive archive
xcodebuild -exportArchive -archivePath ../../output/ios-archive/Mata.xcarchive \
  -exportPath ../../output/ios-export -exportOptionsPlist ExportOptions.plist
asc publish testflight --app 6839800448 --ipa ../../output/ios-export/Mata.ipa \
  --group Internal --wait
```

macOS is the same with a `.pkg`:

```sh
cd apple/MataMac && xcodegen generate
xcodebuild -project Mata.xcodeproj -scheme Mata -configuration Release \
  -destination generic/platform=macOS -archivePath ../../output/mac-archive/Mata.xcarchive archive
xcodebuild -exportArchive -archivePath ../../output/mac-archive/Mata.xcarchive \
  -exportPath ../../output/mac-export -exportOptionsPlist ExportOptions.plist
asc publish testflight --app 6839800448 --pkg ../../output/mac-export/Mata.pkg \
  --version <MARKETING_VERSION> --build-number <CURRENT_PROJECT_VERSION> --group Internal --wait
```

Testers install the Mac build from the TestFlight app on macOS.

Testers: `asc testflight testers list --app 6839800448`;
invite with `asc testflight testers invite --app 6839800448 --email <email> --group Internal`.
The app icon (又, "mata": again) is rendered by `scripts/make-app-icon.swift` (iOS) and
`scripts/make-app-icon.swift --macos` (the macOS icon set); re-run both from the repo
root after changing the design.
