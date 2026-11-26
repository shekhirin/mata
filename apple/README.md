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

A build phase copies the RWKV models (SM98 for RWKV-Instant, SM92 for RWKV-Curve) into
the app with `scripts/bundle-rwkv-model.sh`, reading them from
`${MATA_RWKV_REFERENCE_DIR:-~/projects/oss/anki-rwkv}`. Without that checkout the build
still succeeds and the app schedules with FSRS; set `MATA_REQUIRE_RWKV_MODELS=1` to make
a missing model a build error.

`UITests/Fixtures/uitest-basic.apkg` is synthetic and exported by mata-core; regenerate
it with `/Library/Developer/CommandLineTools/usr/bin/python3 apple/MataIOS/scripts/make-uitest-fixture.py`
from the repo root inside `nix develop` (the e2e driver builds with the Nix toolchain).

### TestFlight

App Store Connect app "Mata SRS" (`com.shekhirin.mata`, team `V3LZ43EQTP`). Release builds
require the RWKV models (`MATA_REQUIRE_RWKV_MODELS=1` is set for Release). Bump
`MARKETING_VERSION` / `CURRENT_PROJECT_VERSION` in `project.yml` for every upload.

Prerequisites: the "Apple Distribution" identity in the login keychain, the "Mata iOS
App Store" provisioning profile installed, and an App Store Connect team API key at
`~/.appstoreconnect/private_keys/AuthKey_<KEY_ID>.p8` (never commit it). Export signs
manually because team API keys may not use Apple's cloud-managed distribution
certificate.

```sh
scripts/build-xcframework.sh
cd apple/MataIOS && xcodegen generate
AUTH=(-authenticationKeyPath ~/.appstoreconnect/private_keys/AuthKey_<KEY_ID>.p8 \
      -authenticationKeyID <KEY_ID> -authenticationKeyIssuerID <ISSUER_ID>)
xcodebuild -project MataIOS.xcodeproj -scheme Mata -configuration Release \
  -destination generic/platform=iOS -archivePath ../../output/ios-archive/Mata.xcarchive \
  -allowProvisioningUpdates "${AUTH[@]}" archive
xcodebuild -exportArchive -archivePath ../../output/ios-archive/Mata.xcarchive \
  -exportPath ../../output/ios-export -exportOptionsPlist ExportOptions.plist "${AUTH[@]}"
```

`ExportOptions.plist` uploads directly (internal TestFlight only). The placeholder icon
is rendered by `scripts/make-app-icon.swift`.
