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
